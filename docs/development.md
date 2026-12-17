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
| `src/aot/{elf,x64_asm,x64_codegen,x64_loops,x64_scalar,a64_codegen,c_codegen,rust_codegen,rust_functions,rust_ops}.goose` | `waot` | Direct x86-64 & AArch64 ELF64 (`ET_EXEC` + `ET_DYN` ABI 8) compilers, plus C99 and Rust source generators |
| `src/wasi/preview1.goose` | `wwasi` | WASI Preview 1 host functions |
| `src/goose_host/host.goose` | `wgoose` | Goose-to-Wasm host imports (`goose.*`, `env.gs_os_*`, timing JSON) |
| `src/conformance/{sexpr,wat,wast}.goose` | `wconf` | S-expression parser, WAT->Wasm encoder, `.wast` runner with `spectest` host |
| `src/component/{wit,binary}.goose` | `wcomp` | WIT parser, Component Model binary decoder (`0x0d`), Canonical ABI layout helpers |
| `src/bindgen/` | `wbind` | WIT-to-Goose and WIT-to-Rust code generator |
| `src/wtime_*.goose` | (entrypoints) | `wtime-cli`, `wtime-aot`, `wtime-wasi`, `wtime-wasi-run`, `wtime-goose`, `wtime-conformance`, `wtime-probe`, `wtime-run`, `wtime-bindgen`, `wtime-c-api` |

---

## Build & Verification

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
not grant guest programs access to the caller's environment. Windows
builds omit the direct host. The Rust
reference at `6946bfe6` uses Unix-only path and argument conversions in
`tools/wtime-goose` and fails to compile for `x86_64-pc-windows-gnu`.

On Windows and both Mac architectures, `wtime-bindgen` accepts WIT
files and package trees. It reads native directory entries, sorts them
before parsing and uses native path separators in diagnostics. Run
`python3 -B scripts/check_bindgen.py --oracle <rust-binary> --bindgen <goose-binary>`
on the target to compare generated Rust, guest bindings, diagnostics and
output files for 155 invocations. The tools use the caller's file access.

The Windows and Mac builds of `wtime-aot` generate Linux ARM64 executables
and shared libraries with `--backend aarch64`. Both support
`build --cache DIR` for ARM64, including reuse and repair of cached artifacts.
Direct output uses an exclusive temporary file and an atomic rename.
The command rejects `--backend x64` after checking the CPU option, as in
Rust. The default Rust backend and `--backend c --cdylib` write source
projects. Both can also compile projects with the
[desktop driver](../src/aot/desktop_driver.goose) using `build --cache DIR`.
It runs the compiler directly with an absolute-only search path, an
isolated working directory and a time limit. A Windows job object or a
Mac process group covers any subprocesses. For `--train`, only the fresh
instrumented executable runs. It receives the explicit arguments and a
private LLVM profile destination. The merged profile contributes to the
optimized program's cache key. Install `llvm-tools` for the selected Rust
toolchain before training.

Like the Rust reference, the driver looks for exact executable names.
On Windows a PATH containing only `rustc.exe` can therefore produce
the missing `rustc` diagnostic. In that case, generate the project with
`-o DIR` and use the installed compiler directly. Both generated library
backends use the native thread stack bounds on Mac and Windows.

Run `python3 -B scripts/check_desktop_aot.py --oracle <rust-binary> --aot <goose-binary>`
to compare error messages, output files, cache reuse, digest checks and
project layouts. On Windows the check builds the generated C and Rust
libraries with Clang and Cargo. On Mac it also tests both compiler
drivers, cache repair and a profile-guided executable. Both systems
exercise memory growth through the public library ABI. The Linux Wine
comparison also accepts `--wine --qemu
/path/to/qemu-aarch64` to run the generated programs.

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
`python -B scripts/check_tls.py --desktop-clients --desktop-server --runner GOOSE_RUN
--oracle RUST_RUN` on the target with a TLS-enabled Rust runner and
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
The stock Rust reader rejects Goose component fingerprints. The
[interchange check](../scripts/check_arm_runner.py) tests that rejection
as well as running both producers' core modules and executing Rust
component bundles with Goose. Pass `--desktop` and the target name
(`x86_64-windows`, `x86_64-macos` or `aarch64-macos`) to that check.

The command cache uses the OS and architecture of the local Store,
the compiler sources, profile and input bytes. On macOS the host
publishes read-only files under an owner-only directory. On Windows
the host opens each directory component relative to the parent handle,
rejects reparse points, and checks the owner and protected access list.
A shared directory owned by the caller gets a separate private
subdirectory. Existing files in the shared parent are never adopted.
Run `scripts/check_store_cache.py --commands-only RUST_RUN GOOSE_RUN`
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
cargo build --locked --manifest-path reference/tools/wtime-wasi-host/Cargo.toml --bin wtime-wasi-run
oracle=reference/tools/wtime-wasi-host/target/debug/wtime-wasi-run
python3 -B scripts/check_native_wasi.py "$oracle" build/wtime-wasi build
```

On Windows add `.exe` to both executable paths. On Linux use the same
Windows binaries and pass `--wine` to the comparison script.

Run the direct host comparisons on a Mac with the same reference checkout.
They compare CLI diagnostics, timing fields, arguments, environment access,
binary file writes and appends, clocks, input and host callbacks.

```sh
cargo build --locked --manifest-path reference/tools/wtime-goose/Cargo.toml
oracle=reference/tools/wtime-goose/target/debug/wtime-goose
python3 -B scripts/check_goose_host.py --oracle "$oracle" --build build
python3 -B scripts/check_goose_imports.py --oracle "$oracle" --build build
```

With Rust `6946bfe6` checked out in `reference`, run on either system
from the Goose checkout with Python in UTF-8 mode.

```powershell
cargo build --locked --manifest-path reference/Cargo.toml -p wtime-cli -p wtime-conformance
python -B scripts/check_cli.py reference/target/debug --build build
python -B scripts/check_native_tools.py reference reference/target/debug build
```

The first command comparison checks exit status, stdout and stderr. It
includes wide paths, an embedded quote, an absent parent and directory
input. The second compares encoded bytes, probe JSON and reports from 25
original Rust script inputs plus the interactions suite. It checks each
runner's binary hash separately. The component inspector has four
Goose-only checks. Pass `--locked` to the second comparison with the
pinned corpus in `.cache` for all four suites.

For a Linux reproduction, use `--wine-oracle PATH_TO_RUST_CLI_EXE` with
`check_cli.py` and a Linux encoder in the positional oracle directory.
Pass `--wine` to `check_native_tools.py` with the Windows reference binaries.
Run Wine and its server in a fresh PID namespace with a private procfs,
for example via `unshare --user --map-current-user --pid --fork --mount-proc`
and a fresh `WINEPREFIX`. Rust consults `/proc/<pid>/exe` before using its
Windows executable path. Wine can resolve that name to another Linux
process with the same numeric ID, which fails the binary hash check.
The Rust corpus selector launches `python3` and `git` by name. Both
Windows executables must be on the runner's PATH or WINEPATH for
locked suites. The local comparison used the Python 3.12.10 embedded
distribution with a copy of `python.exe` named `python3.exe`, and MinGit
2.49.0. Neither tool is linked into Goose.

These tools use ordinary host file access. The CLI runs guest
instructions through the portable interpreter. The tool process has ordinary user privileges. The Windows build does
not include a compiler for arbitrary guest executables.
The 18 Linux descriptor cases in the CLI comparison remain Linux-only.

## Locked conformance suites

The smoke suite runs repository fixtures. To compare the wider corpus, use a Rust `wtime-conformance` binary built from the pinned Rust revision `2fe6f48` (v0.15.0). Build that binary with `cargo build --locked --release -p wtime-conformance` in the reference checkout. The Goose runtime and compiler do not link to the reference.

```sh
for suite in mvp core3 phase3 interactions; do
  python3 -B scripts/conformance.py --suite "$suite" --fetch --oracle /path/to/rust/wtime-conformance
done
python3 -B scripts/check_corpus_counts.py
python3 -B scripts/conformance.py --suite core3 --filter f32 --filter f64 --oracle /path/to/rust/wtime-conformance --report build/float-checks.json
```

Use `--cache DIR` to reuse an existing corpus checkout. The script checks selected file hashes against `docs/architecture/corpus-lock.json`. It runs files separately with a timeout and records diagnostics in `build/<suite>.json`. A failure, unsupported directive, missing result or count mismatch fails the comparison. Without `--oracle` the script only checks Goose results.

`matched_in_clean_files` includes only assertions from files where Goose reported no problems and matched the reference count. Setup directives are counted separately. This metric cannot prove that the two implementations reject every input for the same reason. The historical Rust reports also include execution instrumentation. The Goose comparison measures outcomes and counts.

CI runs all four suites and compares each file with [the pinned Rust results](../tests/fixtures/conformance/rust-counts.json). The baseline records the decoded runner's selected assertions and compatibility counts from the per-file oracle reports. Core and Phase 3 share 258 inputs. Their profiles differ on two expectations in `exceptions/tag.wast`. Together with MVP and the interaction fixtures there are 370 distinct scripts.

The script runner interleaves worker invocations in 2,048-instruction slices. Each worker has its own names, registrations, operand stack and fuel. Workers share memory through explicitly exported shared memories. A matching atomic wait parks the invocation until notification or timeout. Each worker has a 30-second watchdog. Cancellation runs at scheduler boundaries, including while a worker is parked. This tests a deterministic schedule. Native parallel execution, cancellation during a module start function and races under other schedules need separate coverage. The script runner uses the descriptor fixture’s empty `collect` function. The separate embedding test binds the same module to the Goose collector and forces collection while the guest is suspended.

Each explicit profile uses the Rust conformance limits of 10 million fuel per invocation, 512 guest call frames and 64 MiB per memory. The runner recognizes the historical wg-1.0 corpus by the `mvp` path component, as Rust does. It supports the old NaN directives and segment syntax, permits mutable global imports and exports, and checks current instantiation traps for out-of-range segments. Ordinary scripts retain strict MVP settings.

The report counts `compatibility_assertions` separately within the total. These include historical invalid cases rejected by disabled features, segment traps and the expectation changes from Rust v0.15.0 in [compatibility.goose](../src/conformance/compatibility.goose). The latter require the original SHA-256 digest and directive byte offset. They check current behavior for padded indices, unreachable code, writes before a segment trap and stack-switching tags. No assertion is skipped. When using `--oracle`, each file must also match Rust's compatibility count.

### Conformance reports

Use the default Rust release build for these comparisons. Run the following in the repository root.

```sh
python3 -B tools/checks/fetch_corpus.py
build/wtime-conformance run --mode decoded --profile mvp --suite mvp --filter binary --report build/binary.json
python3 -B scripts/check_reports.py --locked --rust-source /path/to/rust --oracle /path/to/rust/target/release/wtime-conformance
```

The runner accepts a file, locked suite name or Core file stem. The optional filter selects a file stem prefix. Named suites check the selected files against the lock. The fetch script also verifies checkout revisions. A report with no selected assertions returns status 1, including a standalone script containing only setup. The positional `run SCRIPT.wast` form remains available for setup tests.

The [comparison](../scripts/check_reports.py) checks stdout, stderr, status, JSON keys and all fields except the five that identify the implementation or describe how to replay it. It independently checks the Goose executable and source hashes, parser name and replay arguments. The build records source hashes and revision in `wtime-conformance.elf.json` next to the executable. A missing manifest or mismatched executable hash leaves the revision uncommitted and source hashes empty.

The four locked suite reports matched the default Rust release on all compared fields, including compatibility notes and worker counts. The [128 single-script comparisons](../tests/fixtures/conformance/report-cases.txt) cover syntax errors, quoted modules, name resolution, traps, exceptions, failed instantiation and multi-error reports. They run one line per file. Additional multiline checks preserve a complete Wasm backtrace in each JSON error. Syntax errors invalidate the report for the entire script. A failed module load leaves the current instance in place. The positional runner retains its own unsupported-directive counts and line-based compilation diagnostics.

With `--rust-source`, the comparison extracts 25 inputs from 19 Rust script tests, including their original profiles and the shared memory fixture. The [Goose harness](../src/test_workers.goose) also checks the 10 ms watchdog and the values captured by the optional `SpectestPrints` sink. The report cases exercise the NaN, allowed set, vector lane and wrong trap checks through the CLI. The historical NaN assertion names work in any directory. The MVP directory still controls historical segment syntax and feature overrides. This covers 23 of the 24 Rust script tests by input comparison or port. The remaining P121 test uses optional Compact counters across repeated runs on a single adapter.

Mismatch diagnostics distinguish the raw bytes of an actual vector from its expected typed lanes and retain alternatives and NaN patterns. The encoder emits the prefix for shared composite types so the binary decoder makes the feature decision. The T136 test compares the decoder rejection, with no shared-everything execution.

Twelve CLI cases cover missing inputs, directories, invalid UTF-8 and report creation. The bootstrap exposes boolean file operations. Other failures, including permissions and device errors, can still give different diagnostics.

The default Rust release accepts decoded and portable modes. Its optional compact, reference and register policies are unavailable. Goose uses metered source execution for both accepted modes. The optional build flags below enable instrumentation.

### Instrumented conformance reports

Use matching compile-time options in the two checkouts. Build the instrumented runner in its own directory to keep the default runner available. These options leave the default execution policies unchanged.

```sh
cargo build --manifest-path "$RUST/Cargo.toml" --locked --release -p wtime-conformance \
  --features opcode-coverage,performance-counters
python3 -B scripts/build.py --target wtime-conformance --out-dir build/instrumented \
  --opcode-coverage --performance-counters
python3 -B scripts/check_reports.py --locked --rust-source "$RUST" \
  --target build/instrumented/wtime-conformance --oracle "$RUST/target/release/wtime-conformance"
python3 -B scripts/check_counters.py "$RUST"
```

With both options enabled, the default Decoded policy produced the same sorted opcode keys, execution counts and preparation summaries as Rust `2fe6f48`. With each option enabled separately, the comparison covered the individual scripts and interactions. The Store comparison also matched all 162 P006 result and counter snapshots.

| Locked suite | Distinct opcodes | Dispatched source instructions | Adapter compilations |
| --- | ---: | ---: | ---: |
| MVP | 173 | 8,986,735 | 782 |
| Core 3 | 495 | 113,356,687 | 2,312 |
| Phase 3 | 579 | 113,429,133 | 2,528 |
| Interactions | 35 | 90 | 8 |

`clear_opcode_coverage(store)` starts or clears collection in one Store. `opcode_coverage(store, out)` replaces the output with sorted keys. Resetting the performance counters leaves coverage intact. Disabling them also disables and clears coverage. The runner merges per-file bitmaps, including initializers and cooperative workers, after successful parsing. Constant expressions contribute to coverage without adding interpreter dispatches. Successful adapter compilations count even when instantiation fails. Validation assertions and unlinkability checks compile outside the adapter.

The runtime collects keys per Store. Rust uses a process-wide bitmap. Independent Goose Stores need explicit merging. These builds do not enable the optional Compact and Register policies. Their preparation and execution reports require separate verification.

### WAT annotations and diagnostics

Run `python3 -B scripts/check_wat.py /path/to/rust-checkout` on a checkout of `2fe6f48`. The [adapter](../scripts/check_wat.py) runs the original three `annotations.rs` tests twice, first with Rust and then with Goose. Rust compiles the emitted Wasm and invokes the exported function. A second comparison checks 68 encoded modules byte for byte and 145 rejections, including stdout, stderr, status and output file creation. It includes the empty module from t012, the compact imports from all three t089 tests and all three t159 inputs.

The adapter also compares all 223 WAT files in the Rust fixtures and examples at `2fe6f48` and `6946bfe6`. Both tools produced 222 identical binaries and one matching diagnostic. The encoder groups consecutive locals with the same encoded value type, preserves explicit table zero in element segments and assigns implicit block types in function order. Function subtypes retain their outer declaration when their signatures are reused. The branch hint section uses function indices including imports and byte offsets from the start of the function body, including local declarations and any preceding folded operands.

The [additional inputs](../tests/fixtures/conformance/encoder-cases.txt) cover 160 distinct cases, one module per line. They check all five export kinds, forward and missing names, inline exports, start declarations, malformed control flow, scalar and vector literals, import order, type errors and diagnostic positions. The encoder now resolves each explicit export and start after indexing the declarations. It preserves duplicate start sections and unmatched control instructions so the binary decoder can reject them in the appropriate phase.

The encoder preserves custom sections before or after a section, including absent sections, and emits names for module entities, locals, labels, fields and parameters. An explicit custom section called `name` suppresses the generated section. Unknown balanced annotations are ignored. An annotation alone still represents a module. The encoder also accepts empty and binary components. Component text fields remain unsupported. The diagnostic checks include malformed annotations, missing compact import descriptors, extra tokens and Unicode source columns. Other text syntax, diagnostics and filesystem errors still need comparison.

## Reference tests and CLI comparisons

Use the release tools from a separate checkout of Rust v0.15.0 (`2fe6f48`). Build them with `cargo build --locked --release -p wtime-cli -p wtime-conformance`. After building the Goose tools, run the following in the Goose checkout.

```sh
python3 -B scripts/test.py --rust-oracle /path/to/rust/target/release/wtime-cli
python3 -B scripts/check_cli.py /path/to/rust/target/release
```

The [version expectations](../scripts/release_versions.py) distinguish the Rust v0.15.0 and v0.16.0 references from Goose v0.17.4. They adjust the expected CLI version line, the generator attribution on the first line of bindings and the C version string. The C smoke client is compiled separately for each expected version. The Store ABI 5 fingerprint keeps its original version field.

The CLI comparison uses a single Rust-encoded module for both programs in each case. It compares stdout and stderr byte for byte as well as exit codes. The 263 comparisons include metadata on unlinked modules, implicit and explicit feature selection, fuel at startup and the end of conditional blocks, suspended and trapping starts, reference values, named frames, tail calls and 6,400 deterministic floating-point results. Four more exports return 160 integer bit patterns for scalar and SIMD operations on quiet and signaling NaNs. Another 46 cases check memory access, including which trap wins when alignment, bounds, overflow and sharing checks overlap. The CLI reports version `0.15.0` for compatibility.

On Linux x64, the public `wtime-cli` is a copy of the native `wtime-cli.host.elf`. It accepts CLI arguments directly and ignores SIGPIPE so a closed pipe ends output successfully. The private linker selects this entry point for the CLI reader. Use `wtime-cli.elf` for the bootstrap host options. The private Linux reader checks regular file size before allocating module storage. It reads at most the selected byte limit plus one from the same descriptor, including for streams and growing files. The [CLI comparison](../scripts/check_cli.py) adds 18 Linux checks for input path errors, sparse files, standard input, closed pipes and a full output device. The direct `wtime-cli.elf` bootstrap uses whole-file reads and checks the limit after reading. The previous compiler lacks a ranged file read import.

The end-to-end suite also builds [a decoder test program](../src/test_decoder.goose) using the same two compilers. It checks all 584 assigned encodings and 93 reserved samples from the opcode ledger with the immediates used by Rust's t008 test. It decodes the nine generated Wasm modules for t024. These checks cover instruction dispatch and binary decoding. They do not measure execution coverage.

### Decoder and validator replay

Run `RUSTUP_TOOLCHAIN=1.99.0 python3 -B scripts/check_diagnostics.py /path/to/rust-checkout` after fetching all four suites. The [diagnostic comparison](../scripts/check_diagnostics.py) uses the pinned Rust `wast` library and the original MVP parser and normalization code to extract invalid and malformed cases from all 370 locked scripts. It runs both public CLIs on each binary with the same profile and compares the exit status and both output streams verbatim. It includes the 11 inputs accepted by the reference under current compatibility rules. Another 1,678 malformed text cases fail before encoding and remain part of the script suites.

After the first 24-script comparison, 329 of 5,447 binary CLI observations still differed from Rust. All 5,447 now match. The changes distinguish an empty operand stack from a typed pop below a block boundary and report failures in the same order for array copies, continuation handlers and descriptor casts.

Add `--oracle-aot "$RUST_AOT"` to replay the same binaries through x64 library compilation. The compiler always uses the current feature profile, so this run omits MVP. Both compilers now reject all 3,796 cases without writing a library. Of these, 3,793 return status 1 and three return status 4. The three exercise forward descriptor references and the two result-bearing tag cases in `exceptions/tag.wast`. A Store can host suspended computations. Standalone executables and ABI 8 libraries reject modules that require that support.

Add `--hosts build` on Linux x64 after building the debug Rust C library and component host under `tools/wtime-c-api` and `tools/wtime-component-host`. The two C libraries receive the same 3,796 binaries plus a function with 50,001 locals. The comparison checks successful module creation for two result-bearing tag declarations, and the full error messages for the other 3,795 inputs. For each rejection it also checks exit status, stdout and stderr from `wtime-run`. The runner rejects 28 unrecognized headers during format detection, before calling the compiler.

The [single-module compiler](../src/runtime/store.goose) records which stage failed. This preserves the distinction between an invalid module, a compiler resource limit and a failure to register types after successful validation. A descriptor outside its recursion group and the local limit previously acquired an incorrect `invalid wasm` prefix on both native hosts.

The [frontend comparison](../scripts/check_frontend.py) replays 1,042 calls from 111 Rust v0.15.0 tests. Each record specifies the original module, feature set, limits and result including diagnostic text and byte offset. There are 545 decoder and 497 validator calls. The harness also sends each validator input to the streaming entrypoint. Custom budgets use full validation, and streaming failures retry a full decode to preserve error order. The decoder tests inspect returned fields including instruction offsets, custom section data, branch hints, descriptors, imports and element types.

The fixture is part of the end-to-end suite. Regenerate it with `python3 -B scripts/check_frontend.py --capture` in a checkout with the Rust commit and Cargo available. This runs the original decoder and validator packages with temporary instrumentation in a disposable checkout. Normal replay requires neither Rust nor network access.

The [incremental validator](../src/validate/incremental.goose) accepts per-body cache reservations in definition order. Supply fresh module and validator arenas and call `ensure_body_validated` before using a deferred body. Only reuse reservations derived from the same body. The loader retains the input bytes and policy and checks that a body fits its reservation before publishing decoded instructions. [The deferred call test](../src/test_incremental.goose) checks the Rust work thresholds, repeat requests, invalid indices and rollback. This API is separate from the AOT artifact cache.

Use `wval::with_validated_module` to inspect validated bytes, the retained configuration and per-function stack and nesting bounds. The callback runs after the last body passes. All three arguments are read-only and scoped to the callback. This preserves ownership during inspection. Goose does not yet expose a persistent immutable certificate like Rust's `ValidatedModule`. The test suite checks that the compiler rejects changing the policy, clearing the decoded function list or supplying an unchecked module in place of input bytes. The Rust replay checks 56 function bounds from 36 successful calls with defined functions.

[Compiler projection](../src/validate/projected.goose) validates even instructions that the visitor discards. `try_validate_projected_with` visits a complete body after it passes, while `try_validate_streaming_with` calls the visitor after each instruction passes. Both take a fresh projection arena and callbacks that receive a body index with the size or instruction. The initializer receives an instruction count in the first case and the byte length including locals in the second. Keep visitor state and the arena private until the operation succeeds. Discard both on failure. Projections reserve the remaining byte length after locals as an upper bound on instruction and immediate counts. For exact limits and diagnostics, use full validation. Use `decode_body` with a fresh module arena to recover complete code and original offsets. The 17 calls from Rust’s projection tests cover malformed tails, resource limits, discarded instructions, branch tables and multi-byte scalar operands.

### Parallel validation on Linux x64

Run `cargo build --locked -p wtime-cli` in the reference checkout. After building both `wtime-cli` and `wtime-run` here, run `python3 -B scripts/check_parallel.py /path/to/rust-checkout`. The [adapter](../scripts/check_parallel.py) runs the original Rust map test and both parallel body tests. It checks the [Goose map](../src/types/parallel.goose) on 10,000 items with 1, 2, 3 and 8 requested threads, an empty input and a deliberately failed worker. Each thread maintains a private counter and the caller checks both its sequence and the output order. A worker can finish initialization after another thread has claimed the last batch, so the number of threads producing results can vary.

The adapter repeats the frontend replay through a native Goose host, including the original one- and four-thread type-work limits and first-error cases. It compares all four CLI commands with Rust on large modules, including distant errors, missing data counts, exact and excessive local counts, disabled features and malformed lengths. Additional cases cover a nonseekable stream, the untrusted profile, `hints` on the generated runner and the 10,000,000-instruction limit. All 66 checks compare exit status, stdout and stderr.

The CLI host reserves 64 GiB of sparse virtual address space per instance. The previous 16 GiB layout gave decoded instructions too small a region for either the runner or the at-limit test. The guest limits are unchanged. In a local run with eight threads, the at-limit module peaked at about 694 MiB resident in Goose and 369 MiB in Rust. Tight virtual address limits can prevent startup or reduce the number of workers.

The CLI selects up to eight threads at 512 KiB of function body bytes. The untrusted worker profile stays on one thread. In a local check with 512 functions, both Rust and Goose used one thread with 1,023 bytes per body and eight threads with 1,024 bytes per body. The previous Goose CLI used one in both cases. The Linux host uses CPU affinity, so a CPU quota can give Rust a different worker count.

The caller participates and joins all workers before releasing the input. Each worker copies the original input from the caller once and creates its own section directory. `check` and `exports` combine local counts, instruction counts and data-count use in source order. The caller handles bodies that require full validation. For `run` and `hints`, workers decode assigned bodies and return type work and stack bounds. The caller charges work in order and replays a failing body with its remaining budget. A failed worker invalidates all partial results. The validator can then retry on the caller.

The map transports immutable bytes and indexed 64-bit results. The private linker supplies thread creation only to hosts built with `parallel=True` that dispatch workers at startup. Other hosts and the portable bootstrap still use one thread. The initial decode into executable storage, projection, incremental validation and code generation remain serial. In particular, a malformed body can stop `run` or `hints` before parallel validation begins. Sharing the decoded tables across Goose instances would avoid repeated decoding and input copies. That requires an immutable representation independent of one instance's allocation regions.

### Probe and feature profiles

The [Goose probe](../src/wtime_probe.goose) implements the development JSON protocol from `wtime-conformance`. Pass a profile and module to validate, then optionally a comma-separated list of zero-argument exports to invoke on one instance. The historical mode names are report labels. Metered invocations use the source interpreter. The probe reserves 3,072 Wasm pages to fit the harness’s 256 MiB process limit. Very large inputs may hit a Goose allocation limit first.

```sh
build/wtime-probe stable-core tests/fixtures/feature_profiles/typed_call_indirect.wasm run
python3 -B -m unittest discover -s tools/checks/tests
probe=/path/to/rust/target/release/wtime-probe
python3 -B scripts/check_probe.py --oracle "$probe"
python3 -B tools/checks/differential.py --target build/wtime-probe --output build/differential \
  --oracle "$probe" --oracle-sha256 "$(sha256sum "$probe" | cut -d' ' -f1)"
```

[The release replay](../scripts/check_probe.py) verifies the generator and fixture hashes in the Rust report, then checks two ordered arrays of responses against SHA-256 digests recorded from Rust `2fe6f48`. With `--oracle` it also compares each result directly. All 1,000 release inputs matched, including diagnostics and offsets (101 valid, 877 malformed and 22 invalid). All 105 combinations of 35 modules and three profiles matched (62 valid and 43 unsupported as expected). The separate execution comparison matched all 100 vectors and Rust results. Node supported 80 and reported 20 unsupported. The original differential report hashes the target launcher. Record `sha256sum build/wtime-probe.elf` separately to identify the native build.

The [profile harness](../src/test_profiles.goose) ports the 28 cases in Rust’s `feature_profiles.rs`. It checks individual proposal switches, dependencies, syntax-only uses, callback results under five feature configurations and typed indirect calls. CI runs these tests, both response digests and the 100 expected execution vectors without requiring a Rust toolchain.

### Deterministic execution comparison

Run `python3 -B scripts/check_tiers.py /path/to/rust-checkout` with the bootstrap tools on PATH. The [adapter](../scripts/check_tiers.py) runs Rust's original `multi_tier_fuzz` test with all features. It then builds a temporary copy that records the generated Wasm and decoded results while retaining the register, compact and reference comparisons. The [Goose harness](../src/test_tiers.goose) invokes the same binaries through the public Store API. It compares returned values, exception payloads, and error kinds, trap codes, messages and backtrace names.

Rust seed `0x0400_5eed_cafe_beef` generates 20 modules each for scalar, SIMD, multiple memories, GC descriptors, exceptions and atomics. Each runs once without fuel limits and once with the generated budget of 3 to 47 units. Against `2fe6f48` on Linux x64, Goose matched 240 of 240 outcomes (86 returns, 148 errors and six exceptions). The first run matched 214. Of the differences, 25 were trap messages. The remaining SIMD case first diverged at `f64x2.sub` when Goose discarded a NaN payload later consumed by integer instructions. These results cover one fixed sequence and Goose's default execution path.

### Numeric boundary cases

Run `python3 -B scripts/check_numeric_cases.py /path/to/rust-checkout` for the four p061 and p062 numeric controls. The [adapter](../scripts/check_numeric_cases.py) records inputs and outcomes in a temporary copy of the Rust tests. The [Goose harness](../src/test_numeric_cases.goose) reads bit patterns, including signed zeros and NaN payloads, and compares return bits, error kinds, trap codes and messages. The integer generator contributed 8,448 calls across 66 exports. The float generator contributed 15,966 calls across 70 exports, plus seven conversion examples.

All 24,421 calls match Rust `2fe6f48` on Linux x64. Initially 16 trapping conversions of NaNs disagreed on the message. The eight trapping instructions now report `invalid integer conversion`. The [snapshot checks](#charged-instruction-snapshots) also cover divide and conversion traps with exactly enough fuel to reach the trapping instruction.

### Instruction results and diagnostics

Run `python3 -B scripts/check_instructions.py /path/to/rust-checkout` for 19 Rust library tests. The [adapter](../scripts/check_instructions.py) uses the Rust test module builder, counting loop and original fused and unfused call sequences. It sends the Wasm bytes, limits and arguments to the [Goose runner](../src/test_instructions.goose). The comparison checks compilation messages and byte offsets, scalar and vector bits, both halves of wide arithmetic results, trap codes and fuel errors. It reads 128 bytes after each fused and unfused call, including calls interrupted by a trap.

Against Rust `2fe6f48`, all 624 results match on Linux x64. Goose `b1dd0de` differed on 126 invalid SIMD modules. The validator now checks alignment, lane, memory index and offset in that order before checking operands. The cases include all 22 vector memory instructions and all three invalid high bits at each of the 16 shuffle positions. A separate local `wtime-cli check` comparison matched status, stdout and stderr on all 183 invalid SIMD modules.

The runner replays all 624 cases twice, first under the original limits and then with warmed Decoded bodies. In the second pass it substitutes a full fuel allowance for unlimited execution to keep the separate register shortcut out of the replay. The short and long counting loops start cold in that pass. Both stay cold after the first call, lower during the second and reuse the same slots on the third. The load fixture also checks the remaining fuel after a trap, including the intervening nop in the unfused variant.

### Decoded instruction groups

Run `python3 -B scripts/check_lowered.py /path/to/rust-checkout` for six Rust library tests. The [adapter](../scripts/check_lowered.py) compiles the original Rust grouping functions and records both candidates at the first instruction and every slot after grouping. The [Goose check](../src/test_lowered.goose) compares all 16 bytes of each slot against the encoded Rust fields. All 196,210 cases matched Rust `2fe6f48` on Linux x64. These include the 194,481 sequences from the four-instruction control test, the original pair and expression examples, every numeric opcode from 0x46 to 0xc4 and offsets on both sides of the 32-bit boundary.

The [Decoded interpreter](../src/runtime/lowered.goose) keeps one slot per source position. It selects groups of two to four instructions that minimize dispatches, preserving all interior positions. A conditional can only finish a group. If fuel or transient stack space runs short, the interpreter dispatches the original instructions individually. Sliced execution, worker cancellation polls, block budgets, cursor requests and diagnostic counters also use individual dispatch.

Goose checks for a warm body at function and loop entries after at least 64 instructions and four times the body length. Rust updates shared heat at straight-line run boundaries. Goose counts charged instructions on the eligible Decoded path and keeps the cache in the local engine. The tests cover the two loop transitions above. They do not establish identical cache publication across host calls, traps or threads.

### Representative runtime workloads

Run `python3 -B scripts/check_workloads.py /path/to/rust-checkout` for the three p066 tests. The [adapter](../scripts/check_workloads.py) loads Rust's original inputs and checks the bytecode and sizes against the test module. The [Goose harness](../src/test_workloads.goose) compares results, error messages and every byte of the 64 KiB memory for each observation.

The parser hash, image filter and breadth-first search each matched 147 observations on Linux x64. These include five fresh Stores for each of three sizes and the memory after preparation, a rejected argument list and cancellation. The other 129 observations per program stop preparation with 0 through 128 fuel units. Of the 387 fuel prefixes, 340 changed at least one byte from the initial 0x5a fill. This compares the default runtime's behavior. Rust also checks optional register cache and dispatch counters.

### Charged instruction snapshots

Import `runtime.invoke` and `runtime.cursor`. Call `wrt::request_materialization_roundtrip(eng, store, function, pc)` with a checked function handle and a zero-based instruction index. The variant `request_materialization_roundtrip_after_visits` takes one more argument for the number of matching visits to skip, up to 100,000. A successful request clears the previous view and remains pending across invocations until it fires or another request replaces it.

The [interpreter](../src/runtime/exec.goose) uses decoded instructions while a request is pending. After cancellation, fuel and operand checks, it detaches the current invocation, records a [diagnostic view](../src/runtime/cursor.goose), and restores all stacks and fuel before fetching the same instruction. The outer caller stays live during reentry. A branch that skips an empty false arm or passes over an `else` now visits its matching `end`. Both previously finished one unit of fuel early.

Pass a caller-owned `wrt::DiagnosticSnapshot` to `wrt::execution_snapshot(store, view)`. It returns false until capture. Read `wrt::materialization_roundtrips(store)` for the cumulative count. The view retains at most 64 frames, operands, globals and prompt depths, and 64 locals and labels per frame. Use each frame's start indices with its counts capped at 64. Memory and table prefixes are concatenated for up to eight of each, with at most 64 bytes or elements per prefix. Reference identities are local to the view. Reading it does not root guest objects.

Run `python3 -B scripts/check_cursors.py /path/to/rust-checkout` after building the tools. Use `--runner /path/to/wtime-conformance` for a separate build directory. The [comparison](../scripts/check_cursors.py) runs 92 original Rust tests in p018, p037 through p043, p045, p047, p050, p060 through p062, p064, p115, p121, p129, p134, p138 and p144 with all features. Its [Goose probe](../src/test_cursors.goose) uses the default engine. Against Rust `2fe6f48` on Linux x64 it matched the following observations.

- Of 1,246 cases, 1,105 captured state and 141 correctly left the request pending. The probes compare results, errors, host calls and every diagnostic field. Cases include suspended and nested calls, reference identity, repeated visits, collection, memory64, one-byte pages, truncation and cancellation. The p043 scalar and p115 prefix cases compare every byte after each tested fuel budget. The 359 dynamic visits from p060 through p062 cover branch tables, repeated loops and mixed numeric slots. Each of those visits has zero fuel left after charging the pending instruction.
- The original p045 generator with seed 20445 supplied 1,000 modules across six families. All 9,189 fuel probes matched, including full 64 KiB images for the memory family. Each module also matched the Rust snapshot at the selected source instruction.
- p047 and p050 compare each source position in two integer functions, a function writing memory and a global, and a nested leaf call. The probes check the order of fuel, operand stack and depth failures. The [call harness](../src/test_calls.goose) also replays 263 inputs for each of three wrapping expressions and checks direct, recursive, imported and nested calls.
- p060 and p061 check fuel and stack limits with live caller operands. p064 covers 125 direct, indirect, reference, recursive and tail call cases. Previously 14 bounds failures and seven null table entries had different messages. The interpreter now reports `table out of bounds` and `null indirect call`. The p042 probes also compare those messages, signature mismatches and `null call_ref` for direct and tail calls at each tested fuel cutoff.
- p129 checks the first and third visits to the same loop instruction at fuel 9 and 35. A second instance running the same code cannot consume the first instance's request. Skipping five visits leaves the selector pending.
- The p064 callback reads a snapshot, collects and invokes a guest child. Its write of 99 survives the return to the guest. The nested case checks the child frame, host root group and independent fuel budget.
- The [Linux worker comparison](../scripts/check_shared_workers.py) checks that the snapshot sees all eight pages immediately after another Store grows shared memory. The original implementation reported one page until the owner synchronized its budget.
- The [continuation comparison](#continuation-budgets-and-unwinding) checks p118 before suspension and p119 inside the resumed function. It verifies the instance, source position, charged boundary and roundtrip count.

The original Rust tests also inspect optional executor counters and policy-specific fallback decisions. These internal checks run on Rust only. The Goose comparison covers the observable cases described here and does not establish parity for every assertion in those 92 tests.

### Runtime limits and exception types

Run `python3 -B scripts/check_runtime_limits.py /path/to/rust-checkout`. The [adapter](../scripts/check_runtime_limits.py) runs seven Rust proposal cases, four cross-tier regressions and three unit tests for active labels and locals. The [Goose harness](../src/test_runtime_limits.goose) reads the original binary fixtures or captures from the Rust generators. The replay covers byte pages, memory64, prechecked mixed-width copies, wide arithmetic, GC under tight budgets, 4,096-field structs, worker policy, cancellation and tail calls. Nine of the first eleven cases passed before the fixes.

- A guest throwing a typed null through an imported tag uses its own module to resolve the payload's type index. The tag's module defines the expected type. The harness checks a caught and an uncaught throw with both an exported tag and a host-created module tag.
- Each live local slot counts as 32 bytes and each structured control label as 64 bytes under Rust's 64-bit policy. The two budgets apply independently. Both also enforce the larger of `max_locals` and `max_total_locals`. The interpreter excludes its function-return sentinels. Compiled interpreter loops and calls defer to per-instruction checks when their maximum live depth could exceed the limit.
- The tests check cleanup after 5,000 nested blocks, 100 try tables with 2,000 catches each, recursion with 50,000 locals, a tail-recursive countdown and repeated branch returns. Two supplementary modules check 63 and 64 bytes for two local slots and 127 and 128 bytes for two labels.

### Store ownership and core exceptions

Use `engine_compile_module` to obtain a `ModuleHandle`. Copies refer to the same validated definitions and control destinations. Keep the Engine and its backing pool alive while using them. A module at slot zero in one Engine previously resolved to the unrelated module at slot zero in another. Instantiation now reports a Link error and host function, tag and GC layout creation report a Host error. Each worker has its own module pool identity even when it shares memory. Numeric module indices used inside script and component plans remain local to the Engine.

Import [`runtime.inspect`](../src/runtime/inspect.goose) to inspect a compiled module. `module_exports` and `module_function_imports` visit declarations in source order without running start. The latter visits ordinary and exact function imports, passing the module name, field name, type index, parameters and results. Names and signatures are borrowed during each visit. `module_branch_hints` replaces the contents of a caller-owned `wdec::BranchHints`. Pooled modules with branch hint metadata retain their source offsets for inspection. `module_source_bytes` reports the binary length. [Control map and validation storage](#control-map-and-validation-storage) describes the two retention queries.

For linked code, `store_instance_function` looks up a function by index, including private functions. `store_instance_exports` visits named handles. `store_external_type` fills a caller-owned `ExternalType` with the selected descriptor, including the live minimum for memories and tables. Read only the fields for its current kind. Use `params` and `results` for functions and tags.

Import `runtime.invoke` to call core functions from an embedder. Use `store_export_func` to get a `FuncHandle`, then pass it to `invoke_handle` or `invoke_handle_with_outcome`. The latter accepts the same callback dispatcher as `invoke_func_with_outcome`. Both check the Store identity, slot and generation before dispatch. Use `store_export_handle` for other exports such as memories and tags.

The [core API harness](../src/test_core_api.goose) creates two Stores that both export `add` at slot zero. Reusing the bare address in the other Store returned 3 for inputs 1 and 2. Passing the first Store's handle to the second now returns a Host error. A second check retains an export from a failing start callback. A new function at the same slot gets a different generation, so only its new handle succeeds. Instance indices and the bare addresses used by `store_instance_export` and `invoke_func` are still local to one Store. Keep the original Store with those indices.

Run `python3 -B scripts/check_core_api.py /path/to/rust-checkout` for the ten core, five exception and one caught-reference tests in a default Rust build. The [adapter](../scripts/check_core_api.py) runs each Rust test target and passes the same fixture directory to Goose. Coverage includes unaligned accesses, growth before atomic access, every fuel budget from 0 to 24 for the fused instruction pairs, exception identity and payloads, and a guest catching a host exception. The caught reference survives collection before any other runtime operation, returns 91 on read and is reclaimed after explicit release. The adapter also runs the caught-reference test with all Rust features to exercise both the decoded and reference executors against the same ownership assertions.

The adapter runs two library and three integration tests from p017. Goose checks a copied 1,000-function module, a retained host type after the handle leaves scope, execution in multiple Stores, foreign module rejection and suspension. The Engine retains pooled definitions for its lifetime. Rust can reclaim an individual module after its last owner drops. The Rust reference counts and final deallocation are outside this comparison.

The eight p022 tests run with all Rust features. Goose checks the shared behaviors on its default engine, including a 64 KiB memory image, collection during host reentry, table mutation, stale or foreign references, and recovery after heap and continuation budget failures. The [continuation adapter](#continuation-budgets-and-unwinding) checks the imported suspension tag across two modules.

Four more tests from Rust's `performance/p020.rs` check observable instruction boundaries. The [Goose harness](../src/test_core_api.goose) checks the first four bytes of memory for every fuel budget from zero through seven. The store takes effect at three units and the function returns at six. A separate callback cancels execution before the next write. With the operand stack limited to two, the caller retains a value while the callee pushes two more. Fuel exhaustion wins at four units and the operand stack limit wins at five. The last case compares 1,024 ordinary and tail calls at a call depth limit of 16.

The same command runs Rust's five `performance/p023.rs` tests in both default and all-feature builds. Goose checks six branch table indices, three typed select conditions, all six fuel budgets from zero through five, a cross-call catch, and suspension followed by collection and resumption. Goose and the all-feature Rust build both check the optional dispatch count at each fuel boundary.

### Reference reflection and collection

Import `runtime.host` to call `wrt::reference_matches(store,value,heap)`. It returns a boolean and an error. Scalars and nulls return false for abstract types. Defined and exact defined types require a module context and return a Host error. Both this query and `wrt::extern_identity` check the Store and generation before inspecting the value. The latter returns the original identity even after `any.convert_extern`. Read a registered value with `wrt::rooted_value(store,token)` and the current guest heap charge with `wrt::gc_payload_bytes(store)`.

Build the reference encoder with `cargo build --locked -p wtime-conformance` in the Rust checkout. On Linux x64, run `python3 -B scripts/check_gc.py /path/to/rust-checkout`. The [adapter](../scripts/check_gc.py) runs 22 original Rust controls and the following checks.

- The [reflection harness](../src/test_gc_reflection.goose) and a Rust client run the same [module](../tests/fixtures/runtime/gc-reflection.wat). They compare 32 identity queries and 512 type queries in the original Store, a different Store and after collection. Eleven foreign or stale values previously returned an empty identity. All now return the same error as Rust.
- The same clients check signed packed reads, overlapping copies, both i31 views and descriptor identity. All 15 trap codes and messages match, including 13 cases that previously differed. The WAST runner separately distinguishes an invalid array destination from an invalid data source. Swapping the two operands must fail both assertions.
- The [collection harness](../src/test_gc.goose) and [host checks](../src/test_hosts.goose) cover cycles, exception payloads, stale handles, root registrations, reentry and null families. Seven p079 snapshots compare live counts, payload charges, logical field bytes and slot counts. The charge drops from 606,208 bytes for 1,024 arrays to zero, then rises to 448 bytes for four small arrays reusing those slots. Host allocator capacity, Rust destructor behavior and root registry capacity remain separate.

### Core linking and call frames

Import [`runtime.linker`](../src/runtime/linker.goose) to keep import definitions separate from a Store's script bindings. Initialize a `wrt::Linker {}` with `linker_init(links,eng)`. Register a `FuncHandle` or `HostHandle` with `linker_define(links,group,name,item)`. The linker owns its names. Repeating a definition returns a Link error and preserves the original item. Importing `runtime.typed` adds a `register_typed_host_func<P,R>(links,eng,store,group,name)` overload. It rejects a duplicate before allocating the host function.

Use `linker_instantiate(links,eng,store,module)` or `linker_instantiate_with_host` with a start callback. Both return an `InstanceHandle` and an error. Reuse the linker across instantiations. Checked lookup rejects a foreign item only when a module imports it. Script and component bindings still use `store_define_link`, a Store-local operation that accepts raw addresses and replaces earlier definitions.

The instance handle works with `store_export_func`, `store_export_handle`, `store_instance_function`, `store_instance_exports` and `exported_typed_func`. Instances and all five external kinds carry a slot generation. After a failed start, private slots can be reused without making a retained handle point at the replacement. The [rollback check](../src/test_calls.goose) retains the instance and its five exports during start, forces failure, then successfully instantiates the same module. All six old handles are rejected, and the original imported host function remains usable.

Run `python3 -B scripts/check_calls.py /path/to/rust-checkout` to run the 30 original all-feature tests from p029 through p034 and the [Goose checks](../src/test_calls.goose) against the same fixtures. A separate [probe](../scripts/check_calls.py) links the default Rust library to check linker errors, independent definitions and Store ownership. Before the fix a foreign function at slot zero resolved to an unrelated local function at that slot.

- p029, p030 and p032 check direct and indirect calls, mismatched signatures, exact float and vector bits, cleared locals and tail calls at depth two. A reentrant callback grows the host function array by 1,024 entries while keeping one object live.
- p031 checks recovery in one Store after a depth failure, an unreachable instruction and a host error. An exception result remains readable after collection. A suspended continuation survives an unrelated call and resumes exactly once.
- p033 and p034 check table changes, nominal casts, typed function references and packed array and struct fields with 16, 256 and 1,024 types. Collection checks include two fields referring to the same leaf, a prior canonical type history and a zero-byte GC limit.

Goose checks the public outcomes on its default engine. Rust's optional reference policy repeats some of the cases. Private frame reuse, allocation counters and dispatch choices remain separate implementation checks.

### Owning invocation results

Import [`runtime.results`](../src/runtime/results.goose) to reuse a caller-owned `wrt::OwnedOutcome {}`. Call `wrt::invoke_into(eng,store,function,args,out)` or supply a callback to `invoke_into_with_host`. Check the returned error before reading `out.kind`. A successful call holds the returned values, the uncaught exception or the suspension tag, payload and continuation. These survive collection and later calls. Treat the fields as read-only and call `wrt::release_outcome(store,out)` on the same Store before reusing the outcome. Release removes the published roots. Retain a separate root for any object you still need.

The older `invoke_handle` returns indices into the Store's result array. These slots remain allocated until Store teardown. A callback can forward a nested borrowed suspension, so the outer call preserves the inner payload slots. Typed calls now discard their own scalar slots after decoding. In the [repeated call check](../src/test_calls.goose), 1,000 scalar calls previously left 1,000 extra slots. The typed guest, typed host and caller-owned paths each leave zero extra slots while retaining a previous five-value borrowed result. This checks array length and published roots. It does not measure allocated capacity.

`scripts/check_calls.py` also runs 14 default Rust library tests from t007, t040, t109 and t113. The [calls](../src/test_calls.goose), [hosts](../src/test_hosts.goose) and [GC](../src/test_gc.goose) checks exercise Store identity, reentrant collection, null reference families and result publication. Rust-specific token cloning and destructor behavior still need separate accounting.

### Trap backtraces

On a trap, `invoke_into` and `invoke_into_with_host` return an error whose `frames` borrow the caller's `OwnedOutcome`. The outcome stores the frames and a copy of their names. You can format the error after other calls or module loads. Finish using that error before reusing its outcome. An error needs no `release_outcome`.

The lower-level `invoke_handle` leaves the guest stack on the Store for lazy inspection. Call `wrt::capture_backtrace` before the next invocation. That list borrows names from the Engine. For nested calls, the Store retains the frame indices for each trapped invocation until the callback exits. Returning the original error forwards its frames. Handling the error or creating a fresh trap discards the inner frames. Prefer the owning API when saving a diagnostic across callbacks.

Run `python3 -B scripts/check_backtraces.py /path/to/rust-checkout`. The [adapter](../scripts/check_backtraces.py) runs three original Rust library tests and compares ten complete diagnostics with the [Goose harness](../src/test_backtraces.goose). They include debug names, export fallback, malformed names, unnamed frames, tail calls, fuel exhaustion and traps crossing instances. Three added callback cases originally kept a handled trap, selected a later trap or attached guest frames to a replacement host error. An owned error also lost all four frames when inspected after a second trap. The comparison now includes 64 further module loads before reading that error and checks forwarding an owned trap without duplicating frames.

### Typed core functions

Import `runtime.typed` to check a core function's parameter and result types at lookup. For example, an export that adds two signed integers can be called as follows.

```goose
type Inputs = wrt::Pair<i32,i32>;

fn add(eng: wrt::Engine&, s: wrt::Store&, inst: i64) -> i32,wtype::Error {
    let f,e = wrt::exported_typed_func<Inputs,i32>(eng,s,inst,"add");
    if !wtype::err_is_ok(e) { return 0,e; }
    return wrt::call_typed(eng,s,f,Inputs {20,22});
}
```

Use `typed_func<P,R>` for an existing Store handle. The [adapter](../src/runtime/typed.goose) checks the Store identity and function generation on each call. `Unit` represents an empty list. Nest `Pair` to combine up to eight values in left-to-right order. Scalars include signed and unsigned 32- and 64-bit integers, both float widths and `V128` with low and high halves. Floating-point conversions preserve signed zero and NaN bits. Traps and resource errors propagate. Use the raw invocation API when you need the payload of an uncaught exception or a suspended continuation.

`register_typed_host_func` checks the engine and name before allocating a function. Call `call_typed_host` to invoke a host directly. For guest imports use `call_typed_with_host` and dispatch the supplied kind and ID to `reply_typed` or `reply_stateful`. The [examples in the test harness](../src/test_typed.goose) include start functions, reentry and reading caller memory. A `TypedStore` borrows both the Store and the application's state. Call `attach_typed` before registering with its session, then `detach_typed` to invalidate the binding. The application keeps both variables. Goose supplies callback code at invocation time. It does not retain a Rust closure in the Store. Different guest callback dispatchers can produce separate interpreter specializations in the Wasm binary.

`engine_init_with_policy` accepts the public policies from a default Rust build. Both `Portable` and `Decoded` resolve to `Decoded`. Other requests fail with `DisabledFeature` before allocating the engine ID. The register executor test's stateful addition runs under the Goose default policy. It verifies the result and host call count. Rust's optional execution policies and its compile-time `Send + Sync` guarantee remain separate gaps.

Run `python3 -B scripts/check_typed.py /path/to/rust-checkout` to run six Rust unit tests per configuration (default and all features, five in common), three external consumer tests and six default configuration tests from p016 and p036. Two additional p016 tests use Rust's archived Reference policy. Goose checks the same signed overflow result and fuel threshold of four under Decoded. The script compares the [eleven Wasm inputs](../tests/fixtures/typed) byte for byte with their Rust sources. `python3 -B scripts/test.py` runs the Goose tests against those files and the existing unhandled suspension fixture. They check the 20,002-instruction fuel boundary and local index 70,000.

### Rust test inventory

The [per-test report](reference-coverage.tsv) compares Rust `6946bfe6`
with Goose on Linux x64. The full run at `a4f52146` covered 17 Rust
configurations. Three supplemental runs on the same build added 38 CLI,
host and interaction comparisons, 18 decoder checks and nine native AOT
comparisons. The Preview 3 HTTP/2 replay also exercised two of six
client cases across multiple Stores. Additional comparisons with the
`750e8694` sources covered conformance, Preview 1 and ARM64 library
calls under QEMU. The conformance adapter runs both the default and
instrumented CLI with the corresponding Rust feature selection.
Each matched 25 embedded WAST inputs, including the report counters
when enabled. The key is workspace, configuration,
test target and name. The 17 configurations overlap. Rust reported 2,329
passes and 10 ignored entries across 2,339 rows. Rust tests can return early.
The Rust result column records what the harness reported.

| Goose evidence | Rows | Interpretation |
| --- | ---: | --- |
| `goose-cli` | 25 | Original subprocess tests passed with the Goose launcher. |
| `goose-tier-library` | 7 | The original auto_tier tests used the packaged Goose library through a Rust test adapter. |
| `goose-c-library` | 6 | C clients and adapted unit tests linked against the Goose library. |
| `goose-generator-rust-macro` | 6 | The Rust macro used the Goose generator. |
| `goose-compiler-rust-store` | 135 | The Rust Store used the Goose compiler in a passing test. This includes the external Scriptw pair. |
| `call-replay` | 569 | Decoder, validator, component, x64 or ARM64 ABI calls matched. The surrounding Rust assertions remain separate. |
| `goose-generator-rust-consumer` | 13 | Rust tests compiled or inspected Goose-generated bindings and checked errors. |
| `adapted-rust-client` | 17 | Original Preview 1 tests ran against a Goose host via a test adapter. |
| `fixture-replay` | 54 | Both CLI configurations matched 19 script and three compact import fixtures each. Ten WIT fixtures matched the generator. |
| `paired-suite` | 691 | A named Rust test ran alongside a successful Goose port or fixture comparison. Individual assertions can differ. |
| `driver-replay` | 47 | The original library driver or its command transcript ran against both producers. |
| `shared-port` | 310 | Both Rust feature configurations passed. This row shares the other configuration's Goose evidence. |
| `stock-reader-rejection` | 2 | Rust rejected the foreign build fingerprint. Both cases passed with the separate pinned reader. |
| `no-compiler-call` | 2 | The adapted test ran without invoking either compiler entrypoint under observation. |
| `opt-in-pair` | 7 | The two decoder audits in both configurations, AOT batch driver, gdev compiler and Scriptw metadata tests ran separately with Goose comparisons. |
| `ignored` | 3 | The continuation and HTTP throughput benchmarks remain deferred to #25. |
| `not-selected` | 323 | Other tests in the same target have evidence. This case was outside the recorded selection. |
| `unmapped` | 122 | The report has no per-case evidence for this target and configuration. |

The [comparison script](../scripts/check_reference_coverage.py) reruns
both Rust selections by exact name for 302 shared rows. The last
shared row uses the same Goose watchdog port for two Rust configurations. Feature
flags can change assertions. The ledger counts only one Goose comparison
per pair. The two CLI metadata tests run the original Rust instructions
with the Goose executable. The decoder compares the same 584 assigned
instructions, 93 reserved encodings and 35 external modules per selection.
The seeded comparison runs seven families, three state checks and the
35-case batch. Its Rust comparator self-test has no Goose invocation.

The HTTP/1 comparison pairs seven tests in both Rust configurations with
Goose wire checks, including complete and bytewise messages and HTTP/1.0
connection closure. Other host comparisons cover six HTTP/2 tests and seven
`wtime-run` tests in the default configuration. Twelve cases also
ran with all Rust features. The [CLI adapter](../scripts/check_run_args.py)
compares all 22 accepted literal argument lists through help or the
first file error, 36 parser rejections and the observable Unix path,
preopen and atomic output behavior. It does not inspect Rust parser
structures. The TLS-enabled certificate parsing assertion and spurious
timer wakeups remain outside this comparison.

The [x64 unit comparison](../scripts/check_x64_units.py) records the inputs
and output of the original native library driver in a temporary Rust checkout.
It matches each image to its test, Wasm, code generation options and inline
bindings. It replays the same inputs through that driver with Goose images.
On the reference machine, 34 named tests produced 69 sequences with 1,275
call requests, including a failed constructor. Two tests already had driver
coverage. Host CPU capabilities can affect the ISA variants exercised.
The comparison covers observable results, including callback effects.
Rust optimization passes, register assignments and training decisions have
no corresponding per-pass comparison.

The gdev test checks deterministic library bytes with one and eight workers
within each compiler. The Scriptw test compares 12 fields from Rust's
metadata decoder for each of three Store images. Neither test runs the
generated application. The Scriptw execution checks are separate.

Run `python3 -B scripts/check_tier_library.py /path/to/rust-checkout`
after a Linux x64 build. The check runs the seven original `auto_tier` tests
and replays them through the five exported host functions in a fresh archive.
The adapter replaces private compiler calls, redirects the cache location and
reads the Goose counters for white-box checks. It leaves the original WAT,
guest calls and expected results intact. Two baseline-only tests use a fresh
image without attaching a session. The cache replay runs in its own process.
The [host guide](wtime-aot/host/examples/auto_tier/README.md) explains
lifetime rules, the eager compilation tradeoff and the Pen comparison.
The Goose full and tiered runs matched the Rust `6946bfe6` full and tiered
frame traces for Bounce, Showcase, Citadel and gdev, 64 frames per game
with empty input. Publication timing, patch size, and file formats differ.

The 445 unselected or unmapped rows and 310 shared rows leave 755 entries
without a separate Goose comparison in those three categories. Other
scripts may exercise some of them. The inventory tracks these gaps in
[#24](https://github.com/mewhhaha/wtime/issues/24). The two stock reader
rejections are separate. The pinned reader passed both, retaining the
check for the producer identity.

The default and all-features builds each produced identical traces from
111 frontend tests, including 545 decode and 497 validation calls. The
report checks both traces against the replayed fixture. It also checks
component decoding, validation and re-encoding for 222 calls from the
all-features Rust host and 213 from the default host. Each configuration
included 28 calls from `main` and one from a generated Rust test. These
calls have no unique inventory entry. The host still ran in Rust, including
TLS. Seven async inputs come from the component library tests. The three
adapted cancellation and callback inputs run separately in the async suite.

To reproduce, build Goose first and use a clean, separate Git checkout of
the Rust revision with the locked sources in its `.cache` directory. Use
Rust 1.99.0 with the Wasm targets, WABT and the same `GOOSEW` and
`WTIME_AOT_BIN` as the build. Keep the build unchanged during the run.
The Scriptw directory holds `smoke.wasm` and `smoke.wasm.runtime.wasm`.
Omitting that option records `skipped-scriptw`. The metadata test also
requires `tiny.wasm`. The gdev input used here had SHA-256
`a78e12b1913d99ae2d4438c5cd3091169bc85beae8758d678cff60d1aff8796f`.
Missing optional fixtures leave the corresponding tests ignored. For the 23 additional
ARM64 test groups, provide QEMU, Zig and an ARM64 glibc sysroot.
Omitting `--arm-qemu` leaves those rows unselected.

```sh
export QEMU_LD_PREFIX="$ARM_SYSROOT"
python3 -B scripts/check_reference_coverage.py "$RUST" --arm-qemu "$QEMU_AARCH64" \
  --out-dir build/coverage --scriptw-dir "$SCRIPTW_DIR" --game "$GDEV/.pen/runtime/game.wasm"
```

The [report generator](../scripts/check_reference_coverage.py) retains the
Cargo logs, adapter logs, individual Store compiler call counts and a JSON
report alongside the TSV. The Store trace runs selected cases individually
to attribute compiler calls. The runtime adapter trace records the names
selected by Cargo, excluding extra observer tests from disposable copies.

Run `python3 -B scripts/inventory_reference.py "$RUST" -o build/rust-tests.json` with
a Rust checkout. The report lists each harness by source and each test by name.
It keeps ignored cases, optional feature configurations and examples separate.
Cargo builds and enumerates the tests. The report alone does not establish a pass,
detect early returns inside a test or establish Goose coverage.

On Linux x64 at `6946bfe6`, the 12 all-feature workspaces listed 1,635 cases
across 93 harnesses, including seven ignored by default. The unfiltered Rust runs
reported 1,628 passes and seven ignored. The separate `auto_tier` example passed
seven tests. The default core workspace lists 497 tests, which overlap the 700
in the all-feature configuration.

Five of the seven ignored cases ran separately on this host.

- The original decoder ledger reported 584 assigned instructions and 93 reserved
  encodings. Run `python3 -B tools/checks/opcode_coverage.py --require-complete`
  from the Rust checkout with the locked sources present in `.cache`.
- With `WTIME_DECODE_CORPUS` pointing to the Goose `tests/fixtures/feature_profiles`
  directory, `cargo test --locked -p wtime-decode t024_external_corpus -- --ignored --nocapture`
  reported 35 decoded modules.
- Both ignored AOT library tests passed with the external Scriptw and gdev inputs present.
  Check the file locations in Rust's `src/x64/tests_unit` before running
  `cargo test --locked --manifest-path tools/wtime-aot/Cargo.toml --lib -- --ignored --nocapture`.
  The gdev test returns early when its input is absent. With game.wasm SHA-256
  `a94973c8bcf4f38fe03be7e8e153640e221719b1f44be10b69b3743f395a8309`, Goose
  `wtime-aot --backend x64 --cdylib --target-cpu x86-64-v3` also produced identical
  libraries with `--jobs 1` and `--jobs 8`. Rust's internal IR verification only runs in Rust.
- The [seeded comparison](../scripts/check_native_seeds.py) checks 56 generated cases,
  three state cases and 35 cases through the ignored batch driver. All matched.
  An older decoded-only `tier_runner` cannot serve as the reference. Rebuild with
  `cargo build --locked -p wtime-runtime --example tier_runner --features register-executor`
  and point `WTIME_TIER_RUNNER` to that executable.

The ignored continuation and HTTP throughput benchmarks remain separate from
conformance testing. The table below counts the 700 core workspace tests including
documentation tests.

| Reference package | Rust tests including separate decoder checks | Goose coverage and remaining work |
| --- | ---: | --- |
| wtime-cli | 6 | The Linux x64 CLI comparison includes bounded regular and streamed input, metadata-only exports, broken pipes, arguments and profiles. Other platforms and the direct bootstrap lack the full I/O coverage. |
| wtime-conformance | 54 | All locked scripts, default suite reports and the three original annotation tests pass. Seven embedding cases have Goose ports. Default-policy instrumentation matches on the [locked suites](#instrumented-conformance-reports). Optional execution policies, additional text diagnostics and native worker threads remain open. |
| wtime-decode | 27 | Both opt-in audits, seven reader and expression tests, and module replay with decoded field checks cover all 27 test names. |
| wtime-runtime | 499 | All 28 feature profile cases and [240 deterministic executions](#deterministic-execution-comparison) pass. See [runtime limits and exception types](#runtime-limits-and-exception-types) for proposal and cross-tier coverage. [Typed core functions](#typed-core-functions) cover guest calls, host state and the default execution policy. See the other host and type cases below. Ownership, cancellation and cross-instance behavior still need broader coverage. |
| wtime-types | 15 | [The type harness](../src/test_types.goose) covers the 14 feature, error and source type cases. The [parallel harness](../src/test_parallel.goose) covers the ordered map test on Linux x64. |
| wtime-validate | 99 | 93 tests contribute calls to replay, including projection and function bounds checks. Two subtype tests and the deferred call test run separately. Three compile-fail checks cover the scoped validation API. The Linux x64 CLI uses [native validation workers](#parallel-validation-on-linux-x64). Persistent immutable certificates and parallel validation on other hosts remain open. |

#### Control map and validation storage

`module_lowered_control_bytes` counts eight bytes per instruction in bodies whose control destinations have been requested. Each entry holds two body-relative 32-bit offsets. During normal execution, constant expressions, straight-line functions and skipped bodies cost no map storage. Explicit instruction inspection can also request a map. The first lookup scans the body once. A start function can trigger it during instantiation. The register interpreter defers the lookup until execution reaches the first structured instruction, even when it has already compiled both arms of a conditional.

`module_function_plan_bytes` counts the two 64-bit bounds retained on each defined function during validation. These are peak operand stack height and maximum nesting. The T044 comparison covers Rust's default configuration. [Optional function plans](#optional-function-plans-and-instruction-effects) add a separate charge. The register interpreter's private code cache is outside this query.

Run `python3 -B scripts/check_control_maps.py /path/to/rust` after building the Rust debug conformance runner. This runs the original T044 test and compares 19 modules with fuel, then 18 without fuel. The infinite loop runs only with fuel. The original 21 comparisons all differed with eager maps. For example, the 36-byte T044 module used to report 64 bytes immediately. Both runtimes now report zero on compilation, 32 after the loop and the same 32 through a copy after a second invocation. Two additional skipped-call cases exposed premature map allocation in register lowering. All 37 comparisons now match, including the source length and retained validation bounds in bytes.

#### Decoded Store diagnostics

Call `reset_performance_counters(s)` before the first operation to enable collection on an individual Store. Subsequent resets clear that Store's totals. `performance_counters(s)` returns a value snapshot. `counter_snapshot_json(snapshot, out)` appends its JSON representation to the supplied buffer. Counters saturate at the maximum unsigned 64-bit value. `disable_performance_counters(s)` stops collection, clears the visible snapshot and restores eligibility for register execution. A fresh Store has collection disabled.

[The event definitions](../src/runtime/perf.goose) follow the 64-bit Rust Decoded diagnostic format. The allocation and clone fields represent source operations in that format. For example, Rust counts a successful scalar load as `read_vec_operations` even when it reads into a fixed buffer. `instruction_clone_bytes` uses the sizes of the Rust immediate payloads. Goose shares those payloads in the module pool. Use a separate allocator measurement to determine actual heap traffic. Collection selects decoded dispatch so that optimized groups cannot hide source operations. The fields for other execution policies stay zero.

Run `python3 -B scripts/check_counters.py /path/to/rust` after building the Rust debug conformance runner. The [comparison](../scripts/check_counters.py) runs the three original P006 tests and compares 162 return values or errors and byte-exact snapshots for 27 modules. It checks two calls per Store with fuel disabled, two units and 64 units. It also checks direct host roots, reset, isolation and saturation. Before moving the SIMD event after the bounds check, six snapshots counted a read on a trapped load. All 162 now match.

The core, continuation and memory comparisons add assertions from p022 through p027 for dispatch, typed select fuel boundaries, catch metadata, host reads, SIMD loads and bulk copies. The register and compact diagnostics, coverage of every host and GC path, and the cost of collecting diagnostics remain open.

#### Optional function plans and instruction effects

Import [`runtime.plan`](../src/runtime/plan.goose) to request per-function hints with `prepare_function_plans`. The default engine retains only validation bounds until an explicit request. Preparation checks the whole module against the work and byte budgets first. The defaults are 100,000 work units and 1 MiB. A declined request leaves existing plans and the decoded module usable. Successful requests share the plan across module copies. `function_layout` visits the admitted parameter, local and result types by reference. `control_destination` looks up a planned label on demand. `handler_range` gives a start and count in the Engine's catch or continuation handler pool.

[`runtime.effects`](../src/runtime/effects.goose) classifies instructions and verifies source PCs, opcodes, effects, control destinations, fuel, cancellation and materialization requirements. Unknown keys require a conservative barrier. A function-wide stack peak cannot certify a transient stack bound at an individual instruction, so the verifier rejects such claims. These APIs inspect metadata and do not select an execution policy.

Run `python3 -B scripts/check_plans.py /path/to/rust` after building the Rust debug conformance runner. The [adapter](../scripts/check_plans.py) runs the ten P019 and P021 library tests and extracts the Rust classifier for a comparison of all 65,536 keys. The [Goose checks](../src/test_plans.goose) include nine invalid metadata changes, 70,001 locals, borrowed nominal types, nested multivalue results and successful invocation after a rejected request. The nested multivalue case used 39 work units and retained 280 bytes including validation bounds.

Default and optional plan charges matched Rust on all 160 runtime fixtures and four generated modules. The generated inputs straddle the work limit with 33,332 and 33,333 no-ops, and the byte limit with 16,383 and 16,384 empty functions. Rust's Compact policy provides the optional charge. The comparison covers metadata independently of the Compact executor. Charges use the 64-bit reference layout and exclude unused capacity in shared Goose arenas.

#### Compact instruction storage

[`runtime.compact`](../src/runtime/compact.goose) prepares optional instruction records for an admitted function with a [function plan](#optional-function-plans-and-instruction-effects). It leaves the execution policy unchanged. Call `prepare_compact` with a module handle, a defined body index and an output `CompactFunction`. Every operation has a 16-byte record, the original instruction position, its classified effect, a unit fuel charge and a cancellation checkpoint. Compound operands are stored separately, with local copies of branch tables, catch clauses, resume handlers and type lists. `verify_compact` checks the engine and module identity, type, origins, records, operand data and accounting against the original body.

The maximum request is 100,000 work units and 1 MiB. A declined request leaves an empty result. Charges use Rust’s 64-bit layout. They describe the admission rule and can differ from actual Goose heap capacity. Goose keeps the source in the engine pool and does not implement Rust’s reference count or fallible vector reservation API. The decoder represents a 16-byte vector with two fixed words, so Rust’s synthetic 17-byte operand has no direct counterpart.

Run `python3 -B scripts/check_compact.py /path/to/rust-checkout`. The [adapter](../scripts/check_compact.py) runs 13 P036, three P037, three P040 and three P114 library tests and adds test-only observers in a temporary Rust workspace. The [Goose harness](../src/test_compact.goose) matched the decisions on all 633 bodies from 166 modules at `2fe6f48`. The accepted bodies contained 4,646 records and 325 separate operands. Both implementations declined the long metadata fixture and the generated 40,000-target branch table. A 10,000-target table fit.

For every accepted body the comparison covers the opcode, form, index, payload, side count, type index, work and retained charge. The harness checks the exact budget, one less work unit and one less byte. It checks selected compound values against the Rust test assertions, changes every side record in turn and requires verification to reject it. It also checks that the original interpreter still returns 7 for the long body and the pair 7 and 9 for the multi-value branch after a declined request.

#### Compact source maps

The [map builder](../src/runtime/compact_map.goose) records the source position of each compact instruction and the possible next positions in source order. The terminal position has a mapping in each direction and no instruction event. A loop branch targets the first instruction inside the loop. A branch out of a block targets the instruction after the matching end. The map keeps duplicate table targets, including the default. Dynamic exception handlers, continuation transfers and typed reference branches can cause the entire map to be declined.

The same [compact comparison](../scripts/check_compact.py) includes the three tiny generated P037 modules. Of 631 bodies with compact records, Rust and Goose both declined 48 maps as unsupported and constructed 583 maps with 14,315 edges. The comparison checks each ordered successor list and the work and byte charges, including one less than the required peak. The verifier reconstructs each map and includes scratch storage and comparison work in its limits. Both implementations verified 582 maps. The 10,000-target table fits the construction budget but its verification exceeds the aggregate work limit. A caller that requires verified metadata must decline that map too.

#### Compact block signatures

The [control planner](../src/runtime/compact_control.goose) records parameter and result counts and the positions of the matching `end` and optional `else` for blocks, loops and conditionals. Its caller supplies a predicate for allowed types. For a type index, the planner charges all parameters and results before visiting any of them. A failed request publishes no blocks. The verifier checks the module, body and engine and reconstructs the plan within the remaining work and byte budgets.

The P040 comparison uses an integer-only predicate. Both Rust and Goose accepted 627 plans containing 131 block records and declined four plans. The comparison includes every recorded position and arity, the work and byte charges, exact and one-short limits, and 11 changes to a multi-value loop plan that must fail verification. The two-parameter, two-result loop consumed four units of signature work. With only three units remaining the predicate was never called. These checks cover planning and verification. The default interpreter still uses its Decoded control path.

#### Compact call bindings

The [direct call planner](../src/runtime/compact_calls.goose) builds the function signature directory in import and definition order. It charges every import and definition, all parameter and result types, and the temporary directory alongside the retained bindings. After linking, each numeric binding records the target generation and both canonical signatures. Imported functions can have a subtype of the expected signature. Reference signatures leave an empty slot. Resolution checks the current Store, instance, source, handle, signature and host status.

The [indirect call cache](../src/runtime/compact_indirect.goose) accepts up to 256 sites, with two targets per site. It checks the current handle before every lookup. Misses go to the canonical subtype registry. Only successful queries can replace a target. Callers supply the function selected by the current table or reference. These are optional library operations. Default execution does not allocate or dispatch through the plans.

Run `python3 -B scripts/check_bindings.py /path/to/rust-checkout`. The [adapter](../scripts/check_bindings.py) runs the six P041 and P042 library tests and observes 160 original modules and two generated modules at the site limit and one above. Both implementations matched on 650 signatures, 279 sites and 55 binding slots in 12 instances. Probing each site in the linked cases with every function forward and backward yielded 154 hits, 98 accepted misses, 168 rejections and 70 evictions. The [Goose checks](../src/test_bindings.goose) also exercise corrupt metadata, stale handles and two links of a single consumer to different guest exports. The adapter supplies host functions for function imports. The failing start and the consumer that imports a table contribute module metadata only.

#### Compact scalar memory access

The [memory planner](../src/runtime/compact_memory.goose) builds an ordered directory of imported and defined memories and records scalar access widths, offsets and address types. It verifies those records against both the decoded instructions and the compact side operands. Each instance binding keeps a Store handle, its generation and the declared memory class. Access checks use the current memory length, including after growth. Decoded and compact operations share the [scalar load and store code](../src/runtime/scalar_memory.goose). Preparing a map leaves the default execution policy unchanged.

Private memory keeps its declared type after an atomic load, store or read-modify-write operation. Rust promotes its backing to synchronized storage. The Goose Store serializes private instructions and records the promotion for access checks, diagnostics and counters. On the original scalar-width fixture a host read at byte 65,536 after the atomic load previously reported `out of bounds`. It now matches Rust's `out of bounds shared memory access`. A compact guest access still checks the entire range first and reports `out of bounds`.

Run `python3 -B scripts/check_compact_memory.py /path/to/rust-checkout`. The [adapter](../scripts/check_compact_memory.py) runs the three P043 library tests and observes all 626 bodies of the 160 performance fixtures. Rust and Goose matched on 88 access maps with 225 scalar operands. On the six P043 fixtures, including a second run of the scalar-width module after atomic promotion, 270 loads, 125 stores and 165 traps matched. The comparison covers loaded bits, written bytes, bounds and address overflow messages, and counters. The [Goose harness](../src/test_compact_memory.goose) also checks metadata corruption, exact work and byte limits, private backing growth and generation reuse. The probes invoke the individual memory operations directly. The [ordinary memory checks](../scripts/check_memory.py) exercise linked guest functions and host growth.

#### Compact instruction prefixes

The [prefix planner](../src/runtime/compact_prefix.goose) records the longest supported straight-line sequence at the start of a body. It accepts integer operations, local accesses, untyped select, drop, nop and direct calls with numeric signatures. The first excluded instruction keeps its original source position, opcode, effect, fuel charge and cancellation checkpoint. If the first operation itself is excluded, the planner declines the body. The sequence and its exit can be verified without changing dispatch.

Run `python3 -B scripts/check_compact.py /path/to/rust-checkout`. The P114 observer compares every record and exit against Rust across the [compact storage corpus](#compact-instruction-storage). Of 633 bodies, 566 admitted prefixes with 1,575 operations. Of those prefixes, 69 contained calls. Both implementations declined 65 at entry and two on budget. In the GC prefix fixture the first 67 instructions are eligible and instruction 67 is the original struct allocation. The [Goose harness](../src/test_compact.goose) checks 14 mutations of the records, ownership, charges and exit there. Prefix admission alone does not establish that the module as a whole fits the work and storage budgets.

#### Compact fusions and inline leaves

The [fusion and leaf planners](../src/runtime/compact_groups.goose) identify pure 3-op (`local.get; local.get; i32.add`) and 4-op (`local.get; i32.const; i32.add; local.set`) integer groups with no interior control entry, plus 6-instruction unary `i32` affine leaf functions (`x * mul + add`). Their [step helpers](../src/runtime/compact_steps.goose) charge logical stack height, fuel and cancellation at every source boundary and materialize either the completed pure prefix or a restored guest activation frame above untouched caller operands on interruption.

Run `python3 -B scripts/check_compact.py /path/to/rust-checkout`. The P047 and P050 observers run all four Rust library tests alongside [the Goose harness](../src/test_compact.goose). Across all 166 modules and 633 bodies, Rust and Goose matched 40 fusion groups in 33 bodies (48 unsupported, three over budget) and two inline leaves in two leaf tables. The Goose checks also verify corruption rejection, interior branch exclusion, internal cancellation at every fusion stage and logical frame restoration across all six leaf boundaries on cancellation and fuel exhaustion.

#### Compact whole-module certificates

The [whole-module certificate planner](../src/runtime/compact_module.goose) prepares call directories, memory directories, optional inline leaves and every eligible whole numeric function or straight-line prefix under the shared module work and byte budgets, then verifies the assembled module before publication. Fault injection covers lowering and verifier allocation/work failures, discarding partial publication cleanly so execution falls back to decoded dispatch.

Run `python3 -B scripts/check_compact.py /path/to/rust-checkout`. The P045 observer runs all three Rust library tests and compares whole-module preparation across all 166 modules. Rust and Goose matched 149 prepared modules (463 whole bodies, 141 prefix bodies and 17 declined slots) and declined the same 17 modules, matching exact attempted work, retained bytes and slot flags on every module. The [Goose harness](../src/test_compact.goose) also replays all 18 whole-module corruption cases, six prefix corruption cases, foreign-module rejection, charge overflow, all four lowering/verifier fault modes, all-decline rollback and MVP feature rejection.

#### Register tier IR, lowering, move schedules, execution and cache

The register tier modules implement bounded admission and IR verification ([`register_ir.goose`](../src/runtime/register_ir.goose)), simultaneous edge-move scheduling with single-scratch cycle breaking ([`register_control.goose`](../src/runtime/register_control.goose)), typed stack-to-slot whole-function and exit-prefix lowering ([`register_lower.goose`](../src/runtime/register_lower.goose)), exact integer/float/memory32 step execution and P144 capacity tracking ([`register_exec.goose`](../src/runtime/register_exec.goose)), and bounded FIFO entry caching with cooldowns, negative caching, pinned lifetime accounting, abort settlement, poison fail-closed guards and saturating lifecycle snapshots ([`register_cache.goose`](../src/runtime/register_cache.goose)). Default dispatch is unchanged.

Run `python3 -B scripts/check_register.py /path/to/rust-checkout`. The [adapter](../scripts/check_register.py) runs 35 Rust `execution::register` library tests alongside [the Goose register harness](../src/test_register.goose). It adds read-only observers to a temporary Rust test build. The comparison initially checked preparation decisions, counts and costs. It now checks the instructions and operands themselves, including source positions, fuel, cancellation checkpoints, stack slots, constant bits, memory arguments, result slots, jump targets and ordered edge moves.

All 161 module records matched. Of 627 bodies, both implementations prepared 472 and declined 155. The prepared bodies contain 2,855 operations and 96 edges. Every one of the 4,096 generated P130 graphs matched on individual moves, scratch use and charges. They total 18,858 steps, 2,401 scratch saves, 2,039,355 work units and 851,872 retained bytes. The 66-body FIFO comparison checks five ledger values after eviction. The Goose harness separately exercises P058 and P131 source snapshots, invalid plans, pinned execution across eviction, continuation capture and P144 working memory. These comparisons do not run each prepared function against every possible input.

#### Runtime library inventory

From `crates/wtime-runtime` in Rust `2fe6f48`, run `cargo test --locked --lib` and `cargo test --locked --lib --all-features`. All 153 default tests and 218 all-feature tests passed locally with zero ignored. Taking the union by full name gives 230 distinct tests, including 12 only in the default configuration.

The following comparisons select 229 distinct Rust library tests alongside Goose checks. This counts selected test names. Individual comparisons cover different subsets of the assertions in those tests. The core calls group also runs four of the 22 GC controls and one of the 18 continuation controls. The table counts each test once. Some controls check private implementation details, so the counts alone do not establish parity.

| Comparison | Distinct Rust library tests |
| --- | ---: |
| [Core calls and ownership](#owning-invocation-results) | 14 |
| [Typed functions](#typed-core-functions) | 7 |
| [Core API](../scripts/check_core_api.py) | 2 |
| [Control map and validation storage](#control-map-and-validation-storage) | 1 |
| [Decoded Store diagnostics](#decoded-store-diagnostics) | 3 |
| [Optional function plans and instruction effects](#optional-function-plans-and-instruction-effects) | 10 |
| [Compact instruction storage](#compact-instruction-storage) | 13 |
| [Compact source maps](#compact-source-maps) | 3 |
| [Compact block signatures](#compact-block-signatures) | 3 |
| [Compact call bindings](#compact-call-bindings) | 6 |
| [Compact scalar memory access](#compact-scalar-memory-access) | 3 |
| [Compact instruction prefixes](#compact-instruction-prefixes) | 3 |
| [Compact fusions and inline leaves](#compact-fusions-and-inline-leaves) | 4 |
| [Compact whole-module certificates](#compact-whole-module-certificates) | 3 |
| [Register tier IR, lowering, move schedules, execution and cache](#register-tier-ir-lowering-move-schedules-execution-and-cache) | 35 |
| [Runtime limits](#runtime-limits-and-exception-types) | 3 |
| [Backtraces](#trap-backtraces) | 3 |
| [Linear memory](#sparse-linear-memory) and cancellation | 13 |
| [Shared workers](#cross-store-memory-and-embedding-interactions) | 12 |
| [Compiled modules in native workers](#compiled-modules-in-native-workers) | 1 |
| [Reference reflection and collection](#reference-reflection-and-collection) | 18 |
| [Continuations](#continuation-budgets-and-unwinding) | 17 |
| [Canonical types and Store limits](#canonical-types-and-store-limits) | 17 |
| [Failed instantiation](#failed-instantiation) | 10 |
| [Instruction results and diagnostics](#instruction-results-and-diagnostics) | 19 |
| [Decoded instruction groups](#decoded-instruction-groups) | 6 |

The single remaining name is `performance_module_ownership::default_feature_store_is_send_and_sync`, a Rust compile-time marker-trait check (`Send + Sync`) with no Goose type-system equivalent (Goose workers isolate per-thread Stores while sharing immutable compiled module pools).

#### Runtime integration targets

The 499 all-feature Rust runtime tests include 218 library unit tests, 218 tests in `tests/performance.rs`, three documentation tests and the 60 tests below. The table maps these 60 Rust cases to Goose checks. It counts a Rust case once even if two Rust policies exercise the same Goose path.

| Rust target | Cases | Goose verification |
| --- | ---: | --- |
| `core` | 10 | [Core API](../scripts/check_core_api.py) with the original binaries |
| `exceptions` | 5 | [Core API](../scripts/check_core_api.py) with guest and host exceptions |
| `exception_root_safety` | 2 | Rust decoded and reference policies, one [Goose ownership case](../src/test_core_api.goose) |
| `feature_profiles` | 28 | [Profile tests](../src/test_profiles.goose) in the end-to-end suite |
| `multi_tier_fuzz` | 1 | [240 generated executions](#deterministic-execution-comparison) |
| `proposals` | 7 | [Runtime limits](../scripts/check_runtime_limits.py) with fixtures and generated binaries |
| `register_parity_regressions` | 4 | [Runtime limits](../scripts/check_runtime_limits.py) on the default Goose engine |
| `typed_api` | 3 | [Typed core functions](#typed-core-functions) with the original Wasm inputs |

#### Runtime cases in performance.rs

From `crates/wtime-runtime` at `2fe6f48`, run `cargo test --locked --test performance -- --list` and repeat with `--all-features` before `--`. The two lists have 86 and 218 tests. The default-only case is `p036_public_default_build_does_not_expose_compact_policy`. The comparison scripts run all 219 distinct names. The union of the selected names matches the union of both Cargo lists. These counts describe the Rust controls selected by each script. They do not imply that Goose implements each optional policy or matches every Rust assertion.

| Comparison | Distinct Rust names | Cases |
| --- | ---: | --- |
| [Typed functions](#typed-core-functions) | 8 | p016 and p036 in a default build, plus both p016 Reference cases |
| [Core API](#store-ownership-and-core-exceptions) | 20 | p017, p020, p022 and p023 |
| [Continuations](#continuation-budgets-and-unwinding) | 28 | p024, p065 and p116 through p120 |
| [Memory](#scalar-simd-and-bulk-memory) | 29 | p025 through p028 and p063 |
| [Calls](#core-linking-and-call-frames) | 35 | p029 through p034 with all features, plus p057, p058 and p130 through p132 with default features |
| [Snapshots](#charged-instruction-snapshots) | 92 | p018, p037 through p043, p045, p047, p050, p060, p064, p115, p121, p129, p134, p138, p144 and five cases in p061 and p062 |
| [Numeric boundary cases](#numeric-boundary-cases) | 4 | p061 integer and three p062 float cases |
| [Representative workloads](#representative-runtime-workloads) | 3 | p066 |

The default policy checks compare numeric results, multi-value returns, and the four bytes stored at offset eight by a direct call under the default, Decoded and Portable configurations. All three select Decoded. Explicit Register selection fails with DisabledFeature.

The last 14 Rust controls cover optional execution policies. Goose exercises their guest workloads with the default engine. These checks leave several differences open.

- p121 checks the numeric, GC, reference and long metadata inputs. The Rust checks inspect preparation limits, publication counts and source dispatches. Goose does not expose Compact preparation telemetry.
- p134 checks fuel budgets 0 through 11, nested callbacks, cancellation and three consecutive suspensions for both ordinary and exact types. The [cursor harness](../src/test_cursors.goose) alternates 40 calls between two Stores using one compiled module. The [Linux worker harness](../src/test_shared_workers.goose) runs the same 40 calls concurrently with separate Engines. Both check isolated memory after each call. The [compiled module harness](#compiled-modules-in-native-workers) now also passes a parent module handle to two native threads and checks the same 40 calls with 100 fuel per call. The threads retain private execution caches. Rust checks shared register dispatch counters.
- p138 and p144 revisit the first export after invoking 66 distinct bodies, check wraparound on the last body, and verify recovery from cancellation. Rust tests cache entry thresholds, eviction, activation capacity and counter reset during reentry. These diagnostics have no direct Goose counterpart. The tests provide no timing evidence.

#### Runtime implementation notes

Goose errors carry an optional module entity context and can borrow [structured frames](#trap-backtraces). Error messages are limited to 256 bytes. The compile thread policy defaults to the calling thread under the standalone bootstrap.

Each engine interns complete recursion groups. The registry accounts for identities, retained bytes and work using Rust v0.15.0 x64 policy units. Repeated definitions share the original charge. See [canonical types and Store limits](#canonical-types-and-store-limits) for the comparison with Rust.

[The host harness](../src/test_hosts.goose) ports ten Rust cases. These cover t007 foreign global handles, t038 table budgets, the four t040 callback tests, t043 memory bounds, t109 null reference families, t152 exact imports and t162 host memory features. Additional checks exercise tag identity, cross-engine registration, object reservations and result types. The conformance runner builds the spectest module with these same host interfaces.

Use `store_create_host_func` for abstract signatures or bind a validated type with `store_create_module_host_func` or `store_create_typed_host_func`. The latter accepts an instance. Callbacks dispatch by kind and ID, consume arguments on the Store stack and leave their results there. The runtime validates argument and result types. [Host memory, table and global interfaces](../src/runtime/host.goose) check store identity and handle kind. Functions and instances still expose local numeric addresses. Slot retirement and general handle generations remain open.

The Rust workspace excludes the following standalone suites. These counts come from the Rust checkout at `6946bfe6` on Linux x86-64. Count each configuration separately because the feature variants overlap. The release evidence under `docs/verification` also belongs to Rust.

| Manifest under `tools/wtime-` | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: |
| aot | 276 | 0 | 2 |
| aot/rt | 26 | 0 | 0 |
| aot/host | 234 | 0 | 2 |
| aot/host, example auto_tier | 7 | 0 | 0 |
| bindgen | 15 | 0 | 0 |
| bindgen-macro | 11 | 0 | 0 |
| c-api | 6 | 0 | 0 |
| component | 66 | 0 | 0 |
| component-host | 193 | 0 | 1 |
| component-host, feature tls | 202 | 0 | 1 |
| goose | 6 | 0 | 0 |
| wasi | 17 | 0 | 0 |
| wasi-host | 71 | 0 | 0 |

Run each with `cargo test --locked --no-fail-fast --manifest-path tools/wtime-<name>/Cargo.toml`, adding `--example auto_tier` or `--features tls` where indicated. Set `WTIME_REQUIRE_C_API_TESTS=1`, `WTIME_AOT_REQUIRE_NATIVE_TESTS=1`, `WTIME_REQUIRE_WASIP2_TESTS=1`, `CARGO_BUILD_JOBS=4` and `RUST_TEST_THREADS=4`. Install the wasm32-wasip2 target. The default component host’s concurrent timer and TCP echo test passed at `6946bfe6`. At `2fe6f48` it took 116.25 ms and 83.97 ms on retry against a 50 ms limit. The TLS configuration passed it. The ignored workloads require external game and Scriptw modules, a differential batch driver, or opt-in continuation and HTTP benchmarks.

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

The installed Linux x64 compiler also handles `build --backend x64` and
`build --backend aarch64` in process. It checks directory ownership and modes,
reads the artifact and digest through open descriptors and verifies the digest
before returning a hit. It publishes the executable and sidecar by separate
renames in the checked entry directory. An incomplete pair requires a rebuild.
The [cache comparison](../scripts/check_aot_cache.py) checks reuse across
the supervised and direct paths, damaged contents and writable directories.

Builds with external toolchains, training or `--time-limit` still use
[the embedded script](../scripts/wtime-aot.sh) for toolchain selection,
cache checks and external deadline supervision.
The ARM64 package uses the script for every invocation. It runs with /bin/sh,
passes arguments separately, and uses /proc/self/exe to locate its own image.
Those paths require the same Unix utilities as the build-tree launcher.
There is no companion executable to copy or extract at startup.
The optional tier library is still a separate
file for applications that load it. For the ARM64 compiler use
`--compiler build/arm64/wtime-aot.elf` after cross-compiling the Wasm with
`build/wtime-aot build/wtime-aot.wasm --backend aarch64 -o build/arm64/wtime-aot.elf`.

### Consecutive field loads on Linux x64

The native emitter can check the furthest byte of several consecutive scalar loads from the same memory-zero address local. It looks ahead at most 32 instructions for repeated `local.get` and load pairs, optionally saving each result to a different local. A change to the address local or any other intervening instruction ends the search. The [library tests](../scripts/check_x64_library.py) check both address widths, an exact end-of-page read, a one-byte overrun, address replacement and visible writes before a trap.

### Standalone AOT comparison

Run `python3 -B scripts/check_aot_cli.py /path/to/rust-checkout` after building Goose. The script runs the original Rust `x64_cli.rs` tests first, then recompiles the same tests with the binary path pointed at the Goose launcher. Rust supplies the independent profile reader. A failure from either suite makes the script exit nonzero.

Rust passed 9/9. Goose originally failed 9/9. The publication and guard changes brought Goose to 3/9. The standalone clock and host changes brought Goose to 4/9. The numeric library brought Goose to 5/9, covering AArch64 artifact production, cache and CLI behavior, guard option validation, standalone clock policy and the combined standalone test. The process library brought Goose to 8/9. With profile generation and use, both compilers now pass 9/9. This covers the CLI integration tests only. The Rust AOT unit tests, host and runtime in the inventory above require separate checks. The combined standalone test covers stdin and arguments, memory64 SIMD, integer printing, abort, trap reporting, float formatting and benchmark input. The original x64 tests inspect AArch64 ELF headers without exercising those guest binaries.

#### Standalone x64 operand and call checks

The [x64 register emitter](../src/aot/x64_vreg.goose) keeps scalar operands in registers, defers constant and local loads, and writes pending operands to the machine stack before entering a shared code path. During validation, the compiler records whether a branch can discard operands below its label arguments. In that case the emitter saves block heights below the register save area and restores them on entry to a loop or exit from a block. Direct calls can preserve pinned locals across functions. A module with a possible tail call to an import uses caller saves because control can return directly from the host.

Run `python3 -B scripts/test.py --rust-oracle /path/to/rust/target/release/wtime-cli`. The [optimized execution checks](../scripts/test.py) compare the default CLI, metered source execution, Rust and standalone x64 exit values for import-free examples. The WASI tail call runs as a standalone executable. During development, five small standalone modules using `proc_exit` exposed these differences against Rust `2fe6f48`. Each now returns the Rust value.

| Case | Before correction | Rust and corrected Goose |
| --- | ---: | ---: |
| Early exit after overwriting parameter zero | 37 | 0 |
| Large constant below five live registers | 90 | 66 |
| Taken branch discarding one extra operand | 17 | 16 |
| Read-only parameters live across a conditional | 3 | 18 |
| Read-only parameters live across a tail call to `args_sizes_get` | 15 | 18 |

The regression tests also cover both paths of a conditional with a result, and a branch table with targets at different heights. The constant test checks all 64 bits before returning a boolean.

Run `python3 -B scripts/check_standalone.py --oracle "$RUST_AOT" --oracle-cli "$RUST_CLI"` with WABT 1.0.42 and the locked core scripts. The [standalone comparison](../scripts/check_standalone.py) appends a Wasm driver to each qualifying module from 24 scalar and control scripts. It preserves the original function indices, checks integer and floating-point results in the guest, and runs each trap in a separate process. The six cases with external reference arguments use distinct i31 tokens converted to extern references.

Both compilers passed 14,090 return checks, 34 setup actions and 95 traps. Before correction, 32 NaN conversion traps had the wrong diagnostic. Both `check` and direct x64 compilation also match the Rust diagnostics on all 664 invalid modules. The x64 compiler previously omitted the backend prefix in all 664 cases and 99 had an additional validator difference. The standalone comparison excludes 140 malformed text assertions and two exhaustion assertions. The locked interpreter suites cover those cases.

#### AOT options and entry points

The [option comparison](../scripts/check_aot_options.py) checks 24 direct and cached library build failures across x64, AArch64, C and Rust. It covers empty input, an empty-stack `drop` and a function declaring 50,001 locals. The last case exercises x64 admission status 4.

Another 72 checks cover nine encodings on both native architectures, each as an executable and a library in both direct and cached builds. They include a result-bearing tag, an imported tag, an imported memory, a descriptor outside its recursion group, four uses of continuations and an explicit element expression with an invalid function index.

The direct command defaults to a Rust guest project. The cached `build` command defaults to compiling that project with Cargo. Pass `--backend x64` or `--backend aarch64` to emit native Linux code directly. A standalone module runs its start section first and then its exported `_start`, if present. The export takes no arguments and returns either nothing or an i32 exit status. Modules without either entry point can still be libraries.

Run `python3 -B scripts/check_aot_options.py --oracle "$RUST_AOT" --aot build/wtime-aot` with WABT, GNU readelf, Rust 1.99.0 and Cargo. On Linux x64 add `--qemu /path/to/qemu-aarch64-static` to run ARM64 programs too. On ARM64 use `--native-only` for the execution and ELF checks. The [adapter](../scripts/check_aot_options.py) compares status and both output streams. Of 133 option checks, 6 matched before the parser change and 133 now match. The adapter also checks 54 callback signatures and diagnostics across four backends, 30 entry and trap cases per architecture, and implicit versus explicit Rust cache reuse for commands and libraries.

For direct native output, `--debug-info` emits DWARF line rows keyed by Wasm body offsets and unwind records for guest frames. The checks compare offsets and verify that each record starts at a line address inside native text. These checks exclude debugger stepping and host stubs. With `--opt-size`, small read-only payloads share the executable's first page and shared libraries use zero-filled memory for the writable context. Larger executables may retain their original layout.

The numeric checks exercise `frexp`, `ldexp` and signed and unsigned conversions under memory32 and memory64. The compiler itself uses both host calls to parse fractional time limits.

Run `python3 -B scripts/check_aot_unwind.py --oracle "$RUST_AOT"` with GDB on the target machine. Add `--qemu /path/to/qemu-aarch64` on x64 with multiarch GDB to cover ARM64. The test stops at the fifth recursive call, both at entry and after the prologue. It checks each guest program counter against the frame and line tables, including the caller in `_start`, then resumes execution. The Linux x64 and emulated ARM64 runs matched Rust `6946bfe6`. Both compilers report Wasm byte offsets in the line table. GDB can display unnamed frames. The test also stops at each instruction in normal scalar and multiple-result return sequences. It checks all five remaining guest frames and the caller in `_start`. Goose passed at 18 x64 and 13 ARM64 stops, including an ARM64 frame with a split stack adjustment. Rust `6946bfe6` passed on ARM64. On x64 GDB reported an invalid caller at `0x8` at the first Rust return, which the script reports separately.

The public native compilers check standalone import names and signatures before selecting the entry point. The [option comparison](../scripts/check_aot_options.py) covers 104 direct and cached entry, import and trap cases across x64 and ARM64. In particular, applications importing private memory view operations now fail at compilation with status 4. The build-time linker includes those operations for the trusted host.

The comparison also checks 24 expired deadlines and stalls all four direct compilers after writing their outputs. With an explicit budget of at least one millisecond and regular input, the launcher uses GNU `timeout` and a private staging directory. Cancellation discards the directory. Successful publication replaces a native file or creates a whole new project by rename. When regenerating an existing project it replaces only generated files individually. Readers can observe mixed versions during those renames. Sub-millisecond limits use cooperative clock checks. The C and Rust emitters poll every 64 functions and before their final writes. Whole-file reads, exact timeout phase diagnostics and interruption during the last rename still have limits.

Cached Linux C builds split the generated source at function boundaries after each MiB. Direct C exports and desktop builds keep three translation units. For modules of at least 128 KiB, the Linux driver prefers Clang when available.

* Automatic optimization keeps operands in typed C locals for functions under 3,000 Wasm instructions. Cached Linux builds also do this for functions under 65,536 instructions with at most 8,192 parameter, local and peak operand slots combined. Larger bodies use the outlined stack implementation. At control-flow joins a generation counter invalidates all local bounds facts in constant time.
* In automatic mode the compiler isolates definitions of at least 256 KiB. It probes for the LLVM switch that skips CodeGenPrepare and uses it only on those units. Explicit optimization levels keep their usual passes.
* `--jobs` bounds concurrent compilers. Zero or an omitted count selects the available CPU count. When there are more units than workers, workers start with the largest isolated functions and helpers. Each free worker claims its next file in the private staging directory. Scheduling leaves the link order unchanged.
* Function-local branch labels allow unchanged units to reuse cached objects after edits to earlier functions. Workers copy verified cache hits and keep new objects private until the link and toolchain recheck succeed. [The C backend comparison](../scripts/check_c_backend.py) checks for duplicate claims, forces link failures at one, two and three workers and checks publication after retry.

The native incremental emitter still runs serially. See [native profiles](#native-executable-and-library-profiles) and [Rust guest training](#rust-source-backend-on-linux) for separate checks.

#### Linux x64 target selection

The `build/wtime-aot` launcher supplies the Linux CPU flags for direct and cached `--target-cpu native` compilations. The raw bootstrap ELF uses the v2 baseline when flags are unavailable. Use `--target-cpu generic` for portable v2 output. The cache and worker threads use the resolved profile. The executable and Library Protocol constructor check the required CPU features and OS vector state before running guest code. Incompatible executables exit with status 1 and print `Unsupported CPU ISA`. The library constructor returns null and sets trap 22.

The [CPU comparison](../scripts/check_x64_cpu.py) checks 25 explicit target names, native selection, cache equivalence, bit operations, a parallel build and shared library execution against Rust `6946bfe6`. Run `python3 -B scripts/check_x64_cpu.py --oracle "$RUST_AOT" --qemu qemu-x86_64` with WABT, objdump, a baseline x86-64 C compiler and a compatible libc. QEMU adds Conroe, Nehalem and Haswell guest CPUs. Hardware shadow stack activation and the full set of Rust vector optimizations remain unverified.

#### Linux ARM64 target selection

Run `python3 -B scripts/check_aarch64_cpu.py --oracle "$RUST_AOT"` on ARM64, or add `--qemu qemu-aarch64 --cc aarch64-linux-gnu-gcc` and set `QEMU_LD_PREFIX` to the guest sysroot. On Rust `6946bfe6` and Goose, eight accepted target names share the same executable code and cache entry on this backend. The test also compares eight rejected inputs and calls a linked library. The cross test runs the executables and client on Cortex-A53 and max under QEMU.

#### Linux x64 shared libraries

Run `python3 -B scripts/check_x64_library.py "$RUST" --oracle "$RUST_AOT" --aot build/wtime-aot --runner build/wtime-run` with the Rust source and compiler from `6946bfe6`, the revision pinned in CI. The script needs Rust, cc, readelf and wat2wasm. The [linked C probe](../tests/fixtures/aot/library.c) originally failed to link on Goose because 17 of the 18 core functions were missing. Both native backends now pass it. The public version query returns 1 for Library Protocol v1 under ABI 8. The private C API linker keeps its own version marker.

The x64, AArch64, C and Rust adapters check the 23 defined dynamic symbols using `readelf`. On Linux x64 and emulated AArch64, Goose and Rust `6946bfe6` passed the same [linked C client](../tests/fixtures/aot/library.c). The [C](../scripts/check_c_backend.py) and [Rust](../scripts/check_rust_backend.py) source adapters run that client against both the original guest and an active-data variant that uses a per-handle cursor to trap on a second read. Both Goose backends passed both inputs. Both reference source backends rejected `memory.init` in the original guest. On the active-data variant their callbacks read the initial global value 100 after the guest stored 101. The [adapter](../scripts/aot_library.py) reports these four reference failures separately and requires Goose to pass every assertion.

The [x64 adapter](../scripts/check_x64_library.py) extracts the original Wasm builders and six unmodified C drivers from `src/x64/tests_abi_faults.rs` in the reference AOT crate. Both Rust and Goose x64 passed 6/6 locally. The drivers cover the 18 functions, host callbacks that use XMM registers, cross-backend calls, 65,537-byte names and small pthread stacks, guarded libraries and memory64. The adapter also checks the ELF NODELETE flag with and without guards. Each compiler generates its own C and Rust comparison libraries. These are driver replays. They exclude the Rust-specific fault injection and guard-handler instruction assertions. Goose keeps explicit bounds checks and leaves the host signal handler installed.

The [shared test adapter](../scripts/aot_library.py) extracts the `scan` and `scan_join` modules, reference calculations, command inputs and expected output from Rust’s `x64/tests_unit/optimization.rs`. Both producers match the original driver on seven calls per configuration, including the result slot after each trap. The tests run with x64 and ARM64 in ordinary and hardened builds, and with C on x64. They cover separate cursor limits, loop exits that share a result, and the difference between an unreachable slice check and an out-of-bounds memory trap. Private Rust IR assertions run only in the original suite.

The [x64 emitter](../src/aot/x64_library.goose) gives each handle its own globals, drop flags, table mapping, memory reservation and checked guest stack. The reservation respects the declared maximum and caller limit. Callbacks switch back to the host stack and MXCSR, with a separate frame for each nested allocator or reset call. A trap restores the suspended state. Default x64 shared objects now export only the 23 Library Protocol functions. Clients linking directly to integer guest symbols must set `WTIME_AOT_DIRECT_EXPORTS=1` when compiling. These compatibility wrappers use a separate, lazily initialized instance and a distinct cache key. The [shared admission rules](../src/aot/library.goose) recognize indexed host views by exported name. Unmarked extra memories have their own reservations and logical lengths.

The same command runs three more original C drivers, from `tests_abi_faults.rs` and `tests_abi_faults/host_rw_driver.c`, for the five additional ABI 8 functions. Both x64 compilers now pass 3/3, up from 0/3 on Goose. The tests cover read-only and writable bindings, exact byte limits, overlap and alias rejection, memory copies in seven directions, SIMD lane access and four pthread workers. The worker snapshots globals, tables and drop flags, shares linear memory and read-only views, disables callbacks and freezes memory capacity. Any writable binding, even an empty one, prevents worker calls and parallel dispatch. The harness compares all 18 invalid host view modules for exit status, stdout and stderr. It also checks one accepted module, the rejection of a writable view by both standalone native backends and, with `--runner`, rejection by both x64 Stores. Build the reference `tools/wtime-component-host/target/debug/wtime-run` first for the latter. These are CLI checks. The original internal Rust incremental admission path remains separate.

#### Linux AArch64 artifact execution

Run `python3 -B scripts/check_aarch64.py "$RUST" --oracle "$RUST_AOT"` on Linux ARM64 with the `6946bfe6` checkout. On x64 with an ARM64 glibc sysroot and a cross compiler, use the commands below. The file tests need a qemu-user version that implements Linux `openat2`. Local results used QEMU 11.1.4 and `--cc "zig cc -target aarch64-linux-gnu"` with glibc 2.41. The [native ARM64 job](https://github.com/mewhhaha/wtime/actions/runs/49277285741/job/151618271534) also passed the self-build, example, both original tests and linked C probe at `fc8eb35` on a GitHub-hosted Linux ARM64 runner.

```sh
export QEMU_LD_PREFIX=/usr/aarch64-linux-gnu
python3 -B scripts/check_aarch64.py "$RUST" --oracle "$RUST_AOT" --qemu qemu-aarch64 --cc aarch64-linux-gnu-gcc
python3 -B scripts/check_aot_cli.py "$RUST" --qemu qemu-aarch64
```

The first command requires both tests in `aarch64_native.rs` with skips disabled. On x64 it removes the architecture guard, runs five ARM64 artifacts through QEMU and cross-compiles the original C caller. It retains the original Wasm builders, cache checks and assertions. Rust and Goose passed 2/2, up from 0/2 on Goose before the ARM64 runtime changes. The standalone case checks WASI, Goose file and environment grants, traps and control flow. The original C driver loads the shared library, calls an imported host function, reads live memory and globals, grows memory, and checks guest traps. Its compute function uses SIMD, passive segments, table growth and copy, an indirect call and a caught exception. Use `--suite standalone` or `--suite cdylib` to isolate a failure. The second command additionally runs three adapted cases from `x64_cli.rs` on ARM64. Both producers passed the file and environment cases including stdin, denied access, reentry and floating-point digits. Both passed the WASI and Goose clock checks, including disabling and rounding clocks. Neither wrote the timing JSON sidecar. The adapted clock test reports that one assertion separately. The nine unmodified x64 tests still require the timing file.

The first command also assembles a [protocol fixture](../tests/fixtures/aot/library.wat) using `wat2wasm` and directly links a [C caller](../tests/fixtures/aot/library.c) to each shared library. This separate probe exercises all 18 core functions in Library Protocol v1, including active allocation and reset inside a callback, four-byte result buffers, the busy handle checks, embedded NULs in names, per-instance segment drops, branch-table targets, a host error, growth limits and recovery from traps. Both producers passed. The driver covers the behavior of the Rust callback unit test with an external client. It does not replay Rust's internal assembler and emulator assertions.

The [ARM64 CI run](https://github.com/mewhhaha/wtime/actions/runs/49282378360/job/151636769554) at `df944e4` also passed the host memory and worker checks on hardware.

Both library adapters now run the unmodified `src/codegen/host_views_driver.c` from the reference AOT crate with its original Wasm input. This additional test invokes the Rust source generator's fixture using other backends. Both compilers passed on x64, C, Rust and emulated ARM64. The ARM64 and C emitters previously rejected the first extending load. They now read the exact input width for six signed and unsigned extending loads, four splats and two zeroing loads. The driver checks every output byte at the last valid address and verifies a trap with no writes one byte later. It also checks two concurrent workers reading the same view.

The ARM64 emitter implements the core Library Protocol v1 symbols under ABI 8. The version function returns 1. The [ARM64 emitter](../src/aot/a64_library.goose) also provides the five host view and worker functions. Both ARM64 producers passed the three original view and worker drivers under QEMU, up from 0/3 for Goose. The [adapter](../scripts/aot_library.py) keeps the original read-only and worker checks in `run_one` and changes the two C entry points to run one ARM64 library each. The writable view driver runs unchanged. The harness compares 18 rejections and runs the three drivers with default options and with `--spectre-mitigations`. These checks verify behavior only. They do not establish which mitigation instructions were emitted. The self-compiled ARM64 Goose compiler reproduced its own executable byte for byte and also passed the suite under QEMU. Guard-page recovery and native Store images remain open on ARM64.

The x64 compiler can now compile its own Wasm to an ARM64 executable. Under QEMU, that compiler ran both original ARM64 tests and the C probe, compiled `examples/hello.goose` from Wasm and produced a byte-identical copy of itself from the same Wasm. CI repeats this on an ARM64 runner. The x64 job uploads the two compiler artifacts and the example Wasm. To repeat the compiler check manually, run the first two commands on x64, copy the `arm` directory to an ARM64 machine, and run the last three there.

```sh
mkdir -p arm && cp build/wtime-aot.wasm arm/ && cp scripts/wtime-aot.sh arm/wtime-aot
build/wtime-aot arm/wtime-aot.wasm --backend aarch64 -o arm/wtime-aot.elf
chmod +x arm/wtime-aot arm/wtime-aot.elf
arm/wtime-aot arm/wtime-aot.wasm --backend aarch64 -o arm/rebuilt.elf
cmp arm/wtime-aot.elf arm/rebuilt.elf
```

For emulation, launch the static compiler with `qemu-aarch64 -L /` in the wrapper. Keep the ARM64 glibc prefix for the dynamic C clients. A sysroot prefix on the static compiler can redirect its root file grant.

Standalone ARM64 now executes start functions, checks memory and table ranges and links the same separately compiled Goose numeric and process helpers as x64. The helpers use private linear memories. Unsupported imports, instructions and layouts produce compilation errors. Remaining gaps include floating-point and vector operations, reference types and the full host surface.

The bootstrap lacks chmod. On Linux, `build/wtime-aot` sets modes on private staging files and publishes them with same-directory renames. Use the launcher for executable outputs. Invoking the underlying `.elf` directly bypasses mode setting. The Goose compiler verifies cached artifacts against SHA-256 sidecars, using the Rust merkle256k format above 256 KiB. It uses the resolved x64 CPU profile for instruction selection and cache identity. Timing output marks unavailable compiler phases and includes linking in emission. On x64, `--guard-pages` reserves inaccessible space around linear memory and commits pages during growth while retaining explicit bounds checks. The AArch64 comparisons cover standalone executables and Library Protocol clients. Native Store hosting, incremental parallelism and cancellation during publication remain open.

#### AOT input and cache checks on Linux

The launcher supplies file type and length before the bootstrap's whole-file read. The compiler rejects nonregular inputs and checks the 64 MiB limit for x64 and ARM64, or 256 MiB for C and Rust. A symlink to a regular input resolves separately from the module name. The launcher creates new private cache directories, rejects group or world writable cache roots and returns absolute paths ending in `<key>/program` or `<key>/library.so`. The two native cache versions changed so older flat entries can remain in place. Reuse requires a digest match and an owner and mode check on both files.

Run `python3 -B scripts/check_aot_cache.py --oracle "$RUST_AOT" --aot build/wtime-aot`. The [adapter](../scripts/check_aot_cache.py) exercises the two `build.rs` unit-test scenarios via the public CLI. Before the change the FIFO exceeded a 1.5 second timeout and a group-writable digest was reused. Both compilers now give matching status and diagnostics on 32 inputs across four backends, direct and cached. The test builds through an absolute symlink, checks unchanged cache hits, changes the digest mode to 0664 and the artifact mode to 0755 in separate trials and requires restoration to 0444 and 0555. It also compares rejection of a writable cache root and a linked cache root.

The launcher's metadata checks and the bootstrap read are separate operations. Concurrent input replacement, growth during a read, descriptor-based limits, cache ancestor ownership, concurrent publication and build deadlines still need work. Use regular input files and a private cache directory. Calling the bootstrap ELF directly omits launcher checks.

#### C source backend on Linux

`build/wtime-aot module.wasm --backend c --cdylib -o project` writes C99 source and headers. To get a shared library directly, use `build/wtime-aot build module.wasm --backend c --cdylib --cache cache`. Both commands require `--cdylib`. The [Goose emitter](../src/aot/c_codegen.goose) uses text templates only for the generated guest project. Building wtime itself still requires only goosew and the previous wtime-aot. The launcher invokes the system C compiler for C guest builds, hashes the preprocessed units and options, verifies immutable cached objects and publishes a checked `library.so`. The default optimization level is O2, switching to O1 for modules with functions of at least 3,000 instructions. Set `--c-opt O0`, `O1` or `O2` to override it.

Generated C headers define `wt_v128` as a 16-byte vector type (`uint64_t __attribute__((vector_size(16)))`) so SIMD bitwise, `bitselect`, `splat`/`replace`, `v128.any_true`, and `i32x4.dot_i16x8_s` ops in [c_simd.in](../src/aot/templates/c_simd.in) stay in vector registers without scalar demotion. Headers always define `WT_MEM0_MIN_BYTES` and emit `WT_ASSUME_MEM0_MIN(n0)` after loading memory 0's length, and straight-line static `u32` upper-bound tracking in [c_functions.goose](../src/aot/c_functions.goose) emits `WT_M0_L_INBOUNDS` / `WT_M0_S_INBOUNDS` for memory 0 accesses proven within `WT_MEM0_MIN_BYTES` (keeping stores volatile under `--guard-pages` for exact trap ordering). Pass `--guard-pages` on Linux (without `--spectre-mitigations`) to reserve an 8 GiB + 64 KiB `PROT_NONE` virtual span for 32-bit memory 0, commit pages on init and `memory.grow` via `mprotect`, catch OOB faults through a thread-local chaining `SIGSEGV`/`SIGBUS` handler returning `TRAP_OOB`, emit volatile unchecked memory 0 loads/stores that preserve dead-load traps and trap ordering, and reject host-view overlaps across the full guard span. The [extended host-range planner](../src/aot/c_host_range.goose) handles loops up to 2,048 instructions, versions variable-step `cursor <= cutoff` loops (including multi-cursor `if`/`br_if` guards, multi-exit joins, and straight-line void blocks), hoists slice-window `unreachable` checks, tracks bitmask/ctz/and/load upper bounds, and eliminates bounds checks on both SIMD and scalar `host_ro` loads for both the C and x64 cdylib backends.

Run `python3 -B scripts/check_c_backend.py "$RUST" --oracle "$RUST_AOT" --aot build/wtime-aot`. The [adapter](../scripts/check_c_backend.py) uses the original Rust builders and four unmodified C drivers from `cgen/tests.rs` at `6946bfe6`. Both compilers pass the semantics driver using the cached build and an independent mapped build from the generated project. The vector driver runs in default, guard-page and hardened builds. Hardened code retains the static classification and the runtime range checks and barriers. A separate driver adds 64 round trips and two more vector masks. Coverage includes 65,536 sign masks, unaligned access, partial writes on traps, multi-result indirect calls, large frames, 128 KiB pthreads, outlining with live operands, mapping reclamation, `--guard-pages` (dead-load traps, trap ordering, `memory.grow`, 4-thread OOB isolation, `min=0` memory, cache key separation), and variable-step `host_range` fast/fallback paths with guard-span overlap rejection. It also checks four escaped names, header selection, the unsupported-architecture diagnostic, cached object digests and the shadow stack ELF property when supported. The Goose check additionally corrupts an object and the final library and verifies reconstruction.

The scalar comparison passes raw bits through 38 exports. It checks
1,350 results and trap codes including signed zero, NaN, infinities,
rounding at half integers and conversion boundaries at powers of two.
Both the scalar-slot and outlined large-function emitters use the same
float lowering. Conversion checks precede any out-of-range C cast.

To check the original benchmark inputs independently of timing, build the
reference release compiler and run
`python3 -B scripts/check_main_kernels.py "$RUST" --compiler /path/to/installed/wtime-aot`.
The [comparison](../scripts/check_main_kernels.py) loads the ECS generator,
five fixtures and ABI driver from Rust `6946bfe6`. Each compiler builds
each kernel in a fresh cache with x64, C and Rust output. A second build
must preserve the library path, contents and modification time. The
driver warms up, resets and runs the same iteration counts as Rust's
benchmark. All six result hashes per kernel must match.

The x64 adapter above exercises seven cross-backend callers with the generated C libraries and compares the 18 rejected host view cases on C too. The full end-to-end suite runs the 18-function protocol probe on both forms of Goose C output. The reference C and Rust generators reject this probe's `memory.init`. With that part removed, their generated code exposes 100 to the callback until a cached global is written back. The two native backends and Goose-generated C expose 101.

These are public CLI replays. The original C tests also inspect private compiler and linker fingerprints and the specific coalesced guard emitted by Rust. Those checks remain separate. The C generator supports indirect calls through multiple immutable function tables and reads and writes to fixed externref tables of up to 4,096 entries each. Function slots are shared, while each instance owns its reference values. Only table zero supplies the parallel worker ABI. The [C comparison](../scripts/check_c_backend.py) checks raw 64-bit tokens in two instances, an empty table, separate indirect-call targets and recovery after bounds and signature traps in short and outlined functions. Mutable function tables and explicit table initializers remain unsupported in this backend.

#### Rust source backend on Linux

The [Goose emitter](../src/aot/rust_codegen.goose) writes a Cargo workspace with an operand and memory interface in `core`, guest functions in `p0` and an executable or a shared library in the root crate. The guest functions and standalone program forbid unsafe Rust. For shared libraries, the generated bridge uses unsafe Rust for the C ABI, memory access, thread stack bounds and floating point state. The compiler embeds those [source templates](../src/aot/templates) as text. Building wtime itself still uses only goosew and the previous wtime-aot.

```sh
build/wtime-conformance encode tests/fixtures/aot/library.wat -o build/library.wasm
build/wtime-aot build/library.wasm --backend rust --cdylib --name guest -o build/guest
cargo build --offline --manifest-path build/guest/Cargo.toml
build/wtime-aot build build/library.wasm --backend rust --cdylib --cache build/guest-cache
python3 -B scripts/check_rust_backend.py "$RUST" --oracle "$RUST_AOT" --aot build/wtime-aot
```

Omit `--cdylib` for programs. The Linux launcher uses Cargo offline and defaults to toolchain 1.99.0. It publishes a read-only executable named `program` or `library.so` and verifies its digest on reuse. The end-to-end suite tests the linked 18-function protocol probe, a missing entry point and recovery after corrupting a program. Standalone guests have a small built-in host for output, integer and float printing, newlines and exit. For the original Goose host, pass `--rt "$RUST/tools/wtime-aot/rt"` at generation or build time. That adds a local crate dependency to the standalone guest. Use `--module-path` to select the guest's program name. The adapter exercises memory64 with both the default and flat memory configurations of the external host.

For profile-guided Rust guest builds, install the selected toolchain’s `llvm-tools` component. Pass `--train` last, followed by the guest command line. The launcher builds an instrumented program and runs it even when the instrumented build was cached. The guest receives null standard streams and an environment containing only `LLVM_PROFILE_FILE`. LLVM merges its raw profiles in private temporary storage. The merged profile digest distinguishes the final cache entries. The deadline covers both builds, the run and the merge.

```sh
build/wtime-aot build input.wasm --backend rust --cache build/guest-cache \
  --rt "$RUST/tools/wtime-aot/rt" --train -- "training input"
python3 -B scripts/check_rust_training.py "$RUST"
```

[The training comparison](../scripts/check_rust_training.py) uses the original Rust guest runtime for both compilers. It checks argument forwarding, reuse of the instrumented and final artifacts, and a distinct artifact after changing the training path. Use `--expect-missing` on a toolchain without LLVM tools to check the error. The launcher rejects `--cdylib --train` with status 1. On Linux x64 the Rust reference tried to run its shared library directly and reported a signal. Goose reports that training requires an executable.

The [Rust adapter](../scripts/check_rust_backend.py) extracts the original Wasm constructors from `src/codegen/tests.rs`. Both compilers matched all 14 admission diagnostics and the standalone multiple-memory rejection. The original host view callers passed against projects compiled with warnings denied. The adapter also runs the two memory64 configurations, checks indirect pair returns and an externref callback through a [C caller](../tests/fixtures/aot/pair.c), and compares numeric output, trap text and exit status. At `2fe6f48`, the reference pair project fails to build with E0433 because the root package uses `wtime_aot_rt::zeroed_u64` without declaring the dependency. The adapter reports that failure and adds the missing dependency to the temporary reference manifest for the execution check. The Goose-generated project builds unchanged.

These checks cover the observable behavior of four original fixtures. They exclude five private optimizer unit tests and the generated-source assertions about global caching, table specialization, memory regions and return conventions. The built-in host lacks the full policy and OS interface. Exact floating point formatting, broader SIMD, large module partitioning, compiler cache identity and resource limits still need comparison.

#### Standalone x64 host

The [Linux x64 host emitter](../src/aot/x64_host.goose) supports WASI stdin, stdout, stderr, guest arguments and clocks, Goose integer printing and process exit. `--no-clock` and `--clock-coarsen-ns` govern guest readings independently of `--timing-json`. The standalone emitter shares the Store’s vector instructions and global layout. Standalone control flow and additional host imports still need work. Some unsupported imports still return placeholder results.

### Native SIMD on Linux x64

The [x64 vreg emitter](../src/aot/x64_vreg.goose) and [SIMD fallback](../src/aot/x64_simd.goose) lower standard and relaxed SIMD directly in XMM registers using x86-64-v2 (SSE2/SSSE3/SSE4.1/SSE4.2) instructions—including 16-byte aligned RIP-relative `pshufb`, `pshufd`, `palignr`, `punpck*`, `shufps`, `psrldq`/`pslldq`, `pmov{sx,zx}*`, `ptest`, `pmulld`, `pmin*`/`pmax*`, `packusdw`, `pabs*`, `pinsr*`/`pextr*`, and pinned-destination `local.set` fusion. Vector arguments and results share the eight floating-point argument and result registers in each direction. Store ABI 5 aligns vector spills to 16 bytes. The host value buffers pack vectors into two adjacent words without padding. A defined vector global uses its own 16-byte cell. Imports point to the provider’s cell.

After fetching the locked Core scripts and building the original Rust C API in debug mode, use WABT 1.0.42 and the same bootstrap tools as for the Goose build. The [comparison](../scripts/check_native_simd.py) runs each image through the [Goose native embedding](../src/test_memory_links.goose), the [Goose C test adapter](../tests/fixtures/c-api/simd.goose) and a [Rust client](../tests/fixtures/c-api/simd.rs.in) linked to the original Store. The public C value type remains scalar. A separate public call checks the unsupported vector return error.

```sh
python3 -B scripts/check_native_simd.py --rust-store "$RUST" --goosew "$GOOSEW" \
  --wtime-aot "$WTIME_AOT_BIN" --library build/libwtime_c_api.so
```

The original Goose compiler accepted 61 of 474 valid modules in the 59 locked SIMD scripts. Those modules contained just 60 of 24,335 actions. After implementing comparisons and floating-point operations, 20,714 actions passed. Lane operations brought the count to 21,404, integer lowering to 24,202 and vector globals to 24,335. The final module needed multiple memories and had no invocations.

Both compilers now build all 474 modules plus all eight from the seven relaxed SIMD scripts. Both Stores passed **24,335 SIMD actions** including 54 traps and **70 relaxed actions** with each compiler’s output. The comparison checks each lane, including permitted NaN classes, and accepts only complete alternatives listed for relaxed operations. Each compiler rejected 669 invalid binaries. The native comparison excludes 509 malformed and two invalid text cases covered by the conformance runner.

The direct embedding used to reject exports with vector parameters or results. They account for 24,198 of the 24,405 actions. The [Store host](../src/wasi/store_machine.goose) now packs both vector halves and aligns each module context to 16 bytes. Five scripts with Rust-generated images previously failed when a SIMD instruction used an unaligned scratch slot. Both the Preview 1 and component hosts reserve alignment space before publishing addresses.

A callback takes nine vectors and returns the last five. It recovers after three host traps with the original error text. Another callback echoes an i64 and 33 vectors from a continuation. The 536 bytes include a vector crossing the 512-byte copy boundary in each direction. Both tests passed with each compiler’s output.

[Additional cases](../tests/fixtures/c-api/simd.wast) check 12 actions covering two private memories, mixed scalar and vector spills, branch and drop widths and four relaxed conversions. Both standalone compilers pass a [mixed global test](../tests/fixtures/c-api/vector-start.wat) that previously trapped in Goose. These Store counts do not measure standalone execution, other architectures or vectors in managed arrays and structs.

### Native GC stack maps on Linux x64

The [Store comparison](../scripts/check_store_original.py) builds ten original test binaries from Rust `2fe6f48`. It also builds copies with `Module::new` replaced by a call to Goose `wtime-run compile` and the Rust Store’s trusted image loader. Both runs use Rust’s collector, host API, snapshot implementation and assertions. Calls directly into Rust compiler internals, including the independent scheduler check, still use Rust. This measures the Goose compiler’s compatibility with that host.

```sh
python3 -B scripts/check_store_original.py "$RUST" --runner build/wtime-run --goosew "$GOOSEW" --wtime-aot "$WTIME_AOT_BIN"
```

The comparison checks the test names reported by each binary and requires every selected case to report a pass, except for the explicitly ignored benchmark. The original host loads each Goose image. The placement fixtures use the original Rust assertions with profiles for the compiler that emitted each image.

| Original Rust integration tests | Rust images | Goose images | Outside the comparison |
| --- | ---: | ---: | ---: |
| `gc_array_bulk.rs` | 2/2 | 2/2 | 0 |
| `prepared_snapshot.rs` | 1/1 | 1/1 | 0 |
| `fast_compile.rs` | 9/9 | 9/9 | 0 |
| `join_allocation.rs` | 1/1 | 1/1 | 0 |
| `short_trap_guards.rs` | 1/1 | 1/1 | 0 |
| `wave2_runtime.rs` | 26/26 | 23/23 | 1 snapshot exchange and 2 separate host ports, including a hardware-dependent test |
| `startup_layout.rs` | 1/1 | 1/1 | 0 |
| `native_outline.rs` | 1/1 | 1/1 | The two compilers use different signed instruction ranges |
| `stack_switching.rs` | 28/28 | 28/28 | 1 opt-in benchmark |
| `store_suite.rs` | 39/39 | 39/39 | 13 |

The [startup layout API](../src/aot/store_startup.goose) records half-open ELF byte ranges for each definition, its reachable blocks, its jump tables and the Store metadata. Call `waot::store_precompile_startup` with a null plan for ordinary placement. Keep the receipt with the exact image that produced it. The function’s `blocks` span indexes `layout.blocks` in reachable reverse postorder. An empty `cold` or `local_rodata` span means the fragment is absent. A plan supplies the input Wasm SHA-256, increasing definition ordinals and increasing hot block indices starting at zero. The compiler puts selected entry fragments first, followed by unselected definitions and cold fragments. It bypasses cached bodies to retain block labels.

The [fixture adapter](../tests/fixtures/precompiled/store_startup.rs.in) passes the original plan inputs to Goose and reads the linked offsets back into the original Rust range types. The original assertions check byte-identical ordinary compilation, hot and cold placement, unchanged metadata and rejection of stale hashes and block counts. The Rust host reloads the split image and collects at all six jump-table destinations with seven keys. An additional check compares both cached bodies with a fresh build. A second test splits two functions with a loop, checks calls and fallthrough across fragments and rejects malformed hints. This covers Linux x64.

The [outline API](../src/aot/store_outline.goose) accepts non-overlapping native instruction ranges grouped by definition. `waot::store_precompile_outline` checks each SHA-256 digest against the unlinked body before patching displacements. The entry bridge is outside the digest. The compiler shares a helper for matching groups and updates the caller’s labels, fixups, collector return addresses and frame offsets. Only sequences of up to 24 recognized stack-neutral integer instructions are eligible. Fixed loads and stores above the current stack pointer are re-encoded with eight extra bytes for the helper return address. Negative or overflowing displacements, stack pointer changes, interior labels, branches and safepoints are excluded.

The comparison also runs both Rust `x64::asm::outline` unit tests and their [Goose ports](../src/test_store_outline.goose). The tests move a spill at offset 120 to 128, which needs a wider instruction encoding, and move a store at offset zero to eight. They verify the linked helper bytes, branch label, collector return address and live root. Six requests with valid digests and invalid instruction selections are rejected. The Goose test adds a displacement that would overflow during adjustment.

The [outline fixture adapter](../tests/fixtures/precompiled/store_outline.rs.in) verifies that Goose rejects the Rust body digests before using separate pinned Goose digests and offsets. These cover a bounds calculation and the interrupt word load and test. The original host checks stale and conflicting requests, bounds traps, interrupts, recovery and identical recursion thresholds with a 64 KiB stack. A supplemental test checks that two calls target one helper in the linked image. It executes the same recursive function with and without a startup split and checks rejection of malformed instruction ranges, groups and definition ordinals.

The [native profile](../src/aot/serialized.goose) accepts `ShortRun` and `FastCompile` as aliases for `Speed` through both configuration setters. The tests compare the resulting images byte for byte with the default. `None` skips the integer leaf and fixed-constructor optimizations. `SpeedAndSize` allows sharing fixed constructors at two eligible sites instead of eight. These settings affect cache reuse. The loader can still use a different optimization setting.

Two [supplemental tests](../tests/fixtures/precompiled/store_features.rs.in) execute code at each optimization level and compare 16 restricted configurations with the original Rust loader. The matching Engine accepts each image, while the default Engine rejects it. For 15 settings both compilers also reject a guest that requires the disabled feature. Branch hints are optional metadata. This comparison checks the profile key for that setting.

The [shared context bridge](../src/aot/store_calls.goose) can return trap status to a direct call site. A short conditional branch can use the preceding long branch to the same trap exit in that function. The original short-guard test checks this machine code, 36 host failures, 36 divide-by-zero traps and a final successful call. The join test collects twice per callback and checks swapped live references after normal and exceptional cross-instance returns.

The runtime cases cover fuel, async calls, moving roots, incremental collection, stack limits, one-byte pages, pooling and the original host’s profiler and conditional memory protection tests. The resident compiler test checks actual Goose reuse counts and compares a fresh image with one built after a function edit. A separate Goose host test covers old-generation reuse. A second test exchanges large-object snapshots between both hosts. The protection-key exhaustion port checks the Rust host’s hardware support result. The image comparisons still use the Rust host. The [prepared restore check](#restoring-a-prepared-native-instance) also runs on the Goose host.

Set `StoreProfile.debug_info` to emit [x64 Store debug records](../src/aot/store_dwarf.goose). The loader checks this setting against the Engine. The read-only segment contains PC-relative `.eh_frame` records for entry bridges and Wasm bodies. The non-allocated DWARF v4 `.debug_line` maps native entries and prologue ends to `module.wasm`. The line is the byte offset of the Wasm body, the column is the function index plus one and the discriminator is the function index. Frame coverage ends before the body’s return sequence, which can move the return PC. It does not cover import adapters, out-of-line helpers or every stack transition in a tail call. Standalone and public cdylib images still need separate debug support.

The linker resolves definition and host entry tables after sizing the unwind records. Before that fix, adding debug information placed the first definition 8,192 bytes before the actual text in an 80-function module and 16,384 bytes before it with 200 functions. The first entry now matches the start of text at 4, 80 and 200 functions. The [split-image regression](../tests/fixtures/precompiled/store_startup.rs.in) calls all 80 exports on both ordinary and split debug images, checks 161 frame records in the split image and verifies that the cold fragment inherits the frame pointer established in the hot prologue.

The original debug test loads the image on Rust, rejects it under the default profile and gets 37 from the exported function. The [supplemental check](../tests/fixtures/precompiled/store_debug.rs.in) uses GNU `readelf` to decode eight frame descriptions and the line program for four functions. Changing the first body’s size reuses three bodies, including their frame offsets. The resulting image matches a fresh build byte for byte. The default profile omits both sections.

Two tests use specialized compiler entrypoints. The [Goose Store compiler](../src/aot/store_compile.goose) accepts a prefix of zero-based definition ordinals. The layout test checks duplicate and out-of-range errors, byte-identical default output, physical ordering, logical indices and calls through an import. The layout, tail-call and exception tests all exercise both inline and shared context restoration in Goose. The image range test loads Goose output from memory and a file with the Rust compiler disabled and calls the file-backed function. The Goose producer uses the original `SpeedAndSize` setting for this test.

Two more tests supply profile data and cross-module inline settings. Before the change the Rust Engine configured with the provider rejected the Goose image and the default Engine accepted it. The [embedding compiler](../src/aot/store_compile.goose) now binds each target index, provider function index, module length and SHA-256 digest into the version in configuration order. The original tests now pass, including rejection by an Engine with a different provider.

The [extra checks](../tests/fixtures/precompiled/store_options.rs.in) deliberately make the host callback return a different value. Both producers expand direct and tail calls, preserve indirect dispatch, handle multi-value results and trap on division by zero. Both reject six invalid configurations. The [Goose implementation](../src/aot/store_inline.goose) measures leaf complexity on decoded Wasm. Its limits differ from Rust’s SSA checks. Metered loops in imported leaves remain unsupported.

WTPGO1 and WTPGO2 function counts guide Store text placement unless the caller specifies an order. Tests compare both placements with explicitly ordered images and reject mismatched module hashes and duplicate WTPGO2 edges. The Store compiler does not yet specialize indirect sites or reorder basic blocks from profile counters.

The [Linux x64 embedding API](../src/aot/store_session.goose) accepts a private trusted directory and a compiler build identity for incremental compilation. Use a digest of the embedding binary for the identity. Treat the directory contents as executable code. The checksum detects accidental damage. This cache is separate from the CLI’s whole-image cache. For in-memory use, keep one `StoreSession` per module and call `store_precompile_resident`. Each session retains the last successful generation.

The [function cache](../src/aot/store_incremental.goose) reuses native bodies and relocates external references, return addresses and root ranges. The compiler still validates the entire input and regenerates bridges, metadata and the linked image. Changes to declarations, custom sections, layout, profiles or context restoration select a different snapshot. The original incremental test reused three of four functions after an edit and all four on a repeat build. Both policies produced byte-identical cold and incremental output. A [supplemental test](../tests/fixtures/precompiled/store_options.rs.in) edits one function in a reordered five-function module, verifies that the export moved and checks the result after moving collection. Disk and resident caches both reused four functions. A damaged disk entry triggered a clean rebuild.

Of the 13 tests outside the native compiler comparison, 12 exercise host APIs without compiling a module. All twelve now have separate ports, ten for the [Goose Store](../src/test_hosts.goose) and two for [Linux x64 memory views](../src/test_memory_views.goose). The comparison runs the original Rust cases and the Goose cases separately. The wide callback test passes nine v128 arguments, traps, retries and checks both halves of all five results in three rounds. Three cases cover nested scopes, packed i16 access and zero padding for i8 arrays.

The [Goose host API](../src/runtime/host_gc.goose) uses types from a validated module, without requiring an instance. A layout works with any Store of its Engine. A root belongs to one Store. Use a separate `RootScope` for each lifetime and release its registrations with `close_roots`. The interpreter stores i16 elements in Value slots and builds a temporary read-only slice for `with_i16_slice`. The tests verify unpaired surrogate units, wrong-Store and wrong-storage rejection, mutation after collection and immediate expiry of inner handles. Two more cases exercise weak references and ephemerons. The [collector](../src/runtime/gc.goose) holds back a value until it reaches both the owner and the key. It clears dead pairs in registered weak arrays and retires handles only after marking succeeds. The tests cover reversed chains, cycles, handle reuse, resource lifetimes and an interrupted trace.

Use `set_host_nursery` to schedule minor collections by logical host allocation size. With a 128 KiB nursery, twelve short-lived 24 KiB byte arrays triggered at least two minor collections without a major collection. Each collection promotes survivors. Minor collections scan older objects for young references, leaving old objects and external resources for the next major collection. The Store byte limit applies independently.

With automatic collection enabled, packed byte arrays with an aligned size of at least 32 KiB bypass the nursery. The [old-space test](../src/test_hosts.goose) repeats the original 32 waves of four 64 KiB allocations under a 1 MiB heap limit, with a 40 KiB sentinel. Before the fix the arrays entered the nursery. Applying the cutoff alone left only 192 KiB of reusable pages because the first zero-filled array had no backing pages. The allocator now backs ordinary old-space arrays up to the nursery size even for a zero fill. The test frees 256 KiB of interior pages and verifies that replacing those arrays leaves the arena length unchanged. It checks all surviving arrays and the sentinel. The bound measures the length of the Store’s page buffer, separate from process RSS or the Goose allocator’s reserved capacity.

The [host snapshot API](../src/runtime/host_snapshot.goose) exchanges WTSN0001 v3 snapshots with the x64 ABI 5 Rust Store. Supply a validated module with the same canonical type assignments in each engine. Capture collects the heap and writes the selected roots in order. Restore requires a fresh Store. It verifies the digest, object boundaries, field references, card entries, budgets and selected roots before allocating. The supported subset is host-only structs and arrays with scalar, vector, packed and nullable anyref or eqref fields. Instances, descriptors, external resources, weak references and continuations need other snapshot support.

The [Goose test](../src/test_host_snapshot.goose) and [Rust adapter](../tests/fixtures/precompiled/host_snapshot.rs.in) each capture a 1 MiB byte array, check the pinned handle across major collection and follow the last of 5,000 references after nursery churn. Both hosts restore the other’s image with one selected root, then with both arrays selected. After another collection, both read the struct field 777. Rust also checks a cycle and a tagged i31 from Goose. Object order can differ, so the card index and file length can differ too. A bad digest and a recomputed digest with a root inside an object both leave the destination empty.

The [Linux x64 protection-key pool](../src/runtime/protection_keys.goose) belongs to one Engine and the thread that opened it. Use the private Linux host linker with memory views enabled. Open a pool with `open_protection_keys`, use `with_keyed_views` for the lifetime of a Store and call `close_protection_keys` after the last Store. Required mode rejects unavailable or exhausted pools. Automatic mode falls back to the default key. The scope unmaps private views before returning a leased key. Shared views use the default key.

The [protection-key test](../src/test_protection_keys.goose) repeats both original Rust pool policies with a two-key cap. It also checks the hardware register around a host callback that returns an error. On a Linux x64 host with MPK, `invoke_with_keys` returned 201 before a bounds trap and 401 after growing an imported private memory. The test read the original and new page keys from `/proc/self/smaps`. The Store comparison runs both Rust MPK unit tests and reports a hardware skip when Rust finds no support. The portable Goose build checks fallback and required-mode rejection separately.

Use `resume_with_keys` after a paused `invoke_with_keys`. The interpreter keeps the stack bounds and remaining fuel, restores host permissions before returning to the caller, and reads the current host mask on each resume. The test pauses first at an instruction boundary and then at a host callback. It checks stale resumes, cancellation and re-entry after unwinding.

For native Store execution, `with_keyed_views` runs each guest segment on the calling thread. `with_keyed_worker` requires a nonzero key and sends each native segment to a fresh Linux thread. The owner blocks until that thread exits, then handles callbacks, growth and collection locally. The worker checks its thread ID and reads back the guest permissions before entering the native stack. It cannot fall back to executing a failed handoff on the owner. The per-transition thread cost is unmeasured. Both modes keep private native reservations under the Store lease through component teardown. Shared linear memory uses the default key. Release all native instances before returning from the scope.

Run `python3 -B scripts/check_store_original.py "$RUST"` with the bootstrap environment. On MPK hardware it compiles [a native guest](../tests/fixtures/precompiled/keyed.wat) with both Store compilers. Both modes check page tags, a callback that suspends after growing memory, a resumed result of 201, a bounds trap, a post-trap read of 101, dropping a second suspended call and final unmapping. Two additional Stores let the test change the host mask between polls. The hardware cases report a skip on hosts without MPK.

The same comparison runs all 22 Linux x64 tests in Rust's
`security_host_boundary.rs` with both compilers. It retains the original
Rust Engine and host assertions. For the disabled-feature test it also
compiles the 13 negative inputs with Goose and loads the corresponding
empty positive controls in the restricted Rust Engines. This caught a
missing check for an empty `metadata.code.branch_hint` section. The Store
now rejects that section whenever branch hinting is disabled.

Two signal backtrace tests originally reported extra frames on Goose images.
The [x64 Store compiler](../src/aot/store_compile.goose) now lets eligible
functions share a frame with their ABI argument adapter. The collector walks
past the saved registers and arguments in one step. Bodies with direct callers,
including resolved indirect calls, still need their own return address.
For a separate body the adapter now stops the stack walk at that return
slot. This keeps the adapter out of guest traces while the enclosing
export or import restores the previous boundary. The
separate layout is also retained for tail transfers, exceptions, continuations,
debug and outline builds. Incremental builds key each body by its calling
convention and relocate the jump to the result adapter. The tests add and
remove a direct caller, compare each rebuilt image byte for byte with a
fresh compilation and invoke both exports. Backtrace equivalence
outside the tested configurations remains unverified. These tests use Rust's
signal handler.

For `security_gc_val_snap.rs`, the comparison reports the eight tests that
use only Rust host APIs separately. The six remaining tests compile guest
modules with each producer. They cover typed references, instance and table
limits, temporary callback roots, shared memory restore and concurrent atomic
operations during snapshot capture and restore. Both sets of images run
inside the original Rust Store.

#### Native pool limits and epochs

For native module admission, set `eng.pool_limits` before creating Stores
or loading images. For example, the following configuration admits a memory
with a declared maximum of three 64 KiB pages.

```goose
eng.pool_limits = wrt::PoolModuleLimits {
    enabled: true,
    max_memory_size: 196608,
    table_elements: 2,
    ..
};
```

By default the policy is disabled. Enabling it limits each module to four
memories, four tables and a 64 MiB context unless configured otherwise.
The host retains its own implementation limits. The optional byte and
element limits default to `-1`. A zero cap requires a declared zero maximum.
An element cap rejects imported tables. The byte limit uses each memory's
page size and applies to private and shared host memory creation as well.
The Store's live memory budget remains independent.

The [Store comparison](../scripts/check_store_original.py) passes 14 freshly
compiled images to [Rust](../tests/fixtures/precompiled/pool_limits.rs.in)
and [Goose](../src/test_pool_limits.goose). The two receivers accepted three
and returned identical diagnostics for eleven, including imports and one-byte
pages.

For cross-Store capacity, share one `wwasi::NativePool` among native
component instances on a single Linux x64 host thread. Give each instance
its own linker and resource table. Set the limits before the first bind
and retain the same pool through teardown.

```goose
var slots = wwasi::NativePool {
    limits: wwasi::NativeCounts { instances: 2, memories: 2, tables: 2 },
    max_warm: 2,
    ..
};
var inst = wcomp::ComponentInstance {
    native_pool: &slots, bindings: linker, resources: table, ..
};
```

The optional pool counts live core instances and defined memories and
tables in `slots.active`. Imports share their owner's allocation. A failed
capacity check leaves the instance available for retry. A published frame
retains its charges even if its initializer traps. Call
`wcomp::release_native(inst)` after the last call or cancellation, including
on errors. At shutdown, call `wwasi::drain_native_pool(slots)` to unmap the
remaining idle reservations. Private unkeyed memory can return to
`slots.warm` only after the runner removes access to the full reservation
and discards its pages. Keyed and shared mappings follow their own release
paths. Worker processes use the separate eventfd counters described below.

Set `slots.total_gc_heaps` to limit the number of active Stores, including
those running modules without GC. Rust charges a Store on its first
instantiation attempt. Goose tracks `slots.stores.len` by Store identity
until the last associated native component is released. Multiple binds
in one Store share one charge. A failed module bind retains the Store
charge, while an admission failure at the Store limit takes no slot.

Managed heaps are allocated on first use. A released heap can return to
`slots.warm_heaps` up to the smaller of `slots.max_warm` and
`slots.total_gc_heaps`. By default Linux discards all pages. Set
`slots.gc_heap_keep_resident` for the heap prefix or
`slots.stacks.keep_resident` for the top of each continuation stack
in bytes. The host rounds up to pages, clamps to usable space and
zeroes the retained bytes. Transfer buffers are always discarded.
Rust `6946bfe6` applies stack residency but only stores the heap setting
in its configuration. The Goose heap setting controls actual scrubbing.

Set `slots.stacks.limit` before binding to cap active async calls and continuation stacks
across these Stores. The default is 1,000. Each instance may also impose a
lower `inst.fiber_pool.limit`. A suspended continuation keeps its slot,
including when a host callback is pending. A polled export holds a slot
for its root through the last poll. Synchronous roots use no slot. The
root lives in the instance frame arena and never enters the free list.
`slots.stacks.active` counts live slots and `slots.stacks.warm` counts
discarded mappings available for reuse. The [polling test](../src/test_native_poll.goose)
parks two stacks, checks rejection in another Store, then checks capacity
after cancellation, a failed nested call and teardown with a pending import.

To share a limit across Linux workers, call `wwasi::open_stack_budget(n)`
once. Require a nonnegative `fd`, then copy the handle into
`slots.stacks.budget` in each worker before use. Keep the descriptor open
until every instance is released and every worker has joined. Inspect
`slots.stacks.failed` for accounting errors and call
`wwasi::close_stack_budget(budget)` once from the owner. Counts and warm
mappings remain local. The kernel semaphore enforces the combined limit.
An abrupt worker exit can strand slots until the host replaces the budget.

The [async pool replay](../src/test_async_pool.goose) uses Rust's
`wave2_runtime.rs` pause guest. It tests a competing Store and worker,
resumes in both directions between owner and joined task, and releases a
pending call. The original Rust test also counts recycled async stacks.
Goose reuses the root in the frame arena. This test leaves host callbacks
and Store ownership with the original thread.

The [reuse test](../src/test_pool_reuse.goose) adds an exported grow
function to the original Rust load fixture. It fills two pages with
`0xa5`, checks each page directly in the native mapping, releases the
first instance and retries the rejected bind. It verifies address reuse,
zero bytes before and after regrowth, and a typed `MemoryOutOfBounds`
trap for the second page before regrowth. The same test independently
exhausts the instance, memory and table limits.

For native epoch interruption on Linux x64, build the embedding with
`memory_views=True` and compile the module with `wtime-run compile --epoch`.
The [epoch replay](../src/test_native_epoch.goose) uses Rust's infinite-loop
fixture with both producers. After the guest calls its entry callback, a
second thread advances the Engine clock twice. The second tick stops the
loop. Further calls, including a leaf compiled by Rust, return
`TrapCode.Interrupt` until the host raises the deadline. The peer Store on
the same clock continues until the third tick.

1. Open a [clock](../src/wasi/store_epoch.goose) with
   `wwasi::open_epoch_clock(clock,eng)` and call
   `wwasi::register_epoch_store(clock,s)` before binding each native Store.
   Registration rejects a foreign Engine or an existing interrupt source.
2. Use `wwasi::set_epoch_deadline(s,ticks)` for a relative deadline. Zero
   stops entry immediately. Updating the fuel budget retains the clock's
   interrupt word. Pass `clock.base` only to a trusted host ticker that
   calls `wwasi::increment_epoch` during the clock's lifetime.
3. After releasing all native instances for a Store, call
   `wwasi::unregister_epoch_store(clock,s)`. Join all tickers before
   `wwasi::close_epoch_clock(clock)`. Check each Boolean result.
   Closing fails while any Store remains registered.

For cooperative fuel polling, compile a metered Store image with `--fuel`, set
`s.budget.has_fuel` and the total `s.budget.fuel`, and pass a
`NativePoll { enabled: true, fuel_interval: 200, .. }` to `start_native_export`.
Zero disables slicing. While `poll.waiting` is set, retain the Store, instance
and poll. A nonzero `poll.pending_debit` means the next guest block needs a
fresh slice. Schedule another poll with `drive_native_export` or set
`s.cancelled` and drive the call to unwind. A zero pending debit means a host
callback is waiting. Supply its results before resuming.

The host reconciles unused fuel before handing control to the caller. Resuming
rechecks the current total and grants enough for at least one block if the
budget permits. Pass the same poll to `collect_native_caller(inst,poll)` to
trace the saved registers and stack at a fuel yield. The test runs on a plain
Store and, where available, both MPK modes. The worker returned 810 after
changing masks between polls. The GC loop returned 12,503,079 and used the
same fuel as uninterrupted execution after three collections while parked.
The test also covers a one-unit interval, a full unsigned 64-bit budget,
exhaustion, cancellation, reduction of a paused budget and reuse after a trap.

For metered native components, call `wrt::fuel_async_yield_interval(s,interval)`
before the first poll of a lift. The interval must be positive and the Store must
have fuel enabled. Omit the interval to disable slicing for subsequent calls.
The component scheduler returns an immediate wakeup for a fuel yield and
preserves the host deadline for a pending import. The
[async harness](../src/test_component_async.goose) compares one-unit slices
with uninterrupted execution on both synchronous and asynchronous lifts.
Callers of the lower-level `NativePoll` interface still drive their own polls.

The [Store comparison](../scripts/check_store_original.py) extracts the original
metered continuation guest from Rust's `stack_switching.rs` and runs it on the
[Goose host](../src/test_native_poll.goose). With a 200-unit interval the
2,000-iteration loop yielded ten times and returned 2,000. The test collects
while the continuation is parked, cancels a nested import with three stacks
live, cancels a loop with two stacks live, then reuses the same poll and Store
for 500 iterations. Goose explicitly resumes with cancellation. The Rust
test separately checks the future's destructor and thread-local state.

On Linux x64, `s.native_signal_recovery = true` opts into one joined task per
native segment, with or without a protection key. This overrides same-thread
entry. The task shares Store mappings and installs private handlers for SIGSEGV,
SIGBUS, SIGILL and SIGFPE on an alternate stack. The owner checks that the
faulting instruction lies in registered guest text before reporting a guest
trap. A worker setup failure ends the call. The host never retries the segment.
The hardware test covers SIGSEGV from a protection-key mismatch, including
after a callback, with one fault frame. Other signals, full stack unwinding
and arbitrary migration of a live Store remain unverified. See the
[security model](architecture/security-model.md) for deployment limits.

Four more cases use [packed byte arrays](../src/runtime/packed.goose) allocated with `scope_i8_fill` or `scope_i8_array`. Untouched pages read as zero. Each array charges the full length plus a header, even when only a few pages are present. The 2 GiB + 16 byte test explicitly raises the interpreter heap limit to 3 GiB and permits 32-bit array lengths. It verifies a pinned large handle and a promoted small handle across collection. A guest edits the host array with fill, data initialization, overlapping copy, set and get. Other cases check bounded allocation, zeros throughout 1,500,000 and 3,000,000 bytes after dirty allocations, and live bytes after repeated reclamation.

The interpreter uses Store-local slot numbers for raw handles. They expire at collection. Use rooted references across collections. Reclamation compacts live pages and shortens the backing buffer. The process may retain capacity.

For [fixed memory views](../src/runtime/memory_views.goose), use `build_linux_host(..., memory_views=True)` with the private Linux linker. Create 64 KiB-page memory32 regions with `create_view_memory` inside `with_view_store`. Only the requested pages alias the shared arena. Serialize accesses, reserve a disjoint destination until `restore_view` and call `close_memory_views` after the Store callback returns. The views own the mappings until that final close. A private buffer detaches on successful growth, including zero-page growth. A shared alias keeps its original extent. The test verifies byte exchanges, cross-page reads, recovery of the original arena and the absence of the mapping operation from the public compiler.

### Native worker compatibility with dd

#### Running the dd Handle test with three Store implementations

On Linux x64 build the standard Goose library and Rust main's
`tools/wtime-c-api`. Install `wat2wasm`, the dd build dependencies and the
Rust toolchain specified by dd. Use a trusted local dd checkout. Set
`GOOSEW` and `WTIME_AOT_BIN` to the Goose compiler and bootstrap compiler.

```sh
oracle="$RUST/tools/wtime-c-api/target/debug/libwtime_c_api.so"
python3 -B scripts/check_dd_store.py "$DD_REPO" --oracle "$oracle"
python3 -B scripts/check_dd_store.py "$DD_REPO" --require-mpk
python3 -B scripts/check_dd_store.py "$DD_REPO" --service --oracle "$oracle"
python3 -B scripts/check_dd_store.py "$DD_REPO" --service --require-mpk
```

The [driver](../scripts/check_dd_store.py) archives dd HEAD without local
edits. It runs the pinned Rust host first. Only the temporary copy of
`PureWasmInstance` uses the [C client](../tests/fixtures/dd/store.rs.in).
The driver checks dynamic linkage before launching each test in a fresh
process. Pass `--target-dir DIR` to reuse Cargo dependencies. The service
build also compiles the JavaScript engine and storage dependencies.

In the local dd_v8 tests the original Handle guest logs, hibernates into
DDPW0001, wakes and spins until another thread terminates it. The
cancellation case checks a live peer and reuse after an interrupt. The
[Fetch fixture](../tests/fixtures/dd/fetch.rs.in) checks duplicate headers,
a binary body, response limits, HEAD, invalid status, corruption, hibernation
and reuse after a trap. The unkeyed comparison uses the fixtures' declared
four-page limits and rejects a smaller host budget in the adapter.

`--require-mpk` builds a separate [Goose worker library](../src/c_api_worker.goose).
Only that library exports `wtime_worker_store_new`. Each unpooled Store
leases one Linux protection key until its private memory has been unmapped.
The owner thread runs one guest with one private 64 KiB-page memory.
The byte limit applies to initial memory, growth and snapshot restore.
The constructor rejects missing PKU support and exhausted keys. A guest
runs with access to key zero and its own key. The caller's mask is restored
before a callback or return to the host. A watcher can only send epoch
ticks to the dedicated Engine. The process still shares ordinary host
memory. These local tests use trusted inputs. They do not establish safe
co-location of mutually untrusted tenants.

The [limit test](../tests/fixtures/dd/limits.rs.in) checks a fractional page,
growth failure, an undersized restore, growth after wake and dd's zero-limit
default on the pinned and keyed hosts. The [Linux key test](../tests/fixtures/dd/keys.rs.in)
observes distinct live mappings in `/proc/self/smaps`, reaches exhaustion,
releases a slot, allocates a replacement and checks teardown. With `--require-mpk --qemu qemu-x86_64` the test also compiles a
[client](../tests/fixtures/dd/no-keys.c) for Nehalem. Use `--cc` and a
QEMU sysroot wrapper if the local toolchain targets newer CPUs. The standard
Rust C ABI lacks the keyed constructor. Run the two comparisons separately.

`--service` runs the original six `runtime::service` worker tests. Five
deploy Wasm through the real local service. The sixth runs JavaScript and
stays on the Rust host as a control. The service, admission, log callback,
hibernation envelope and compression still come from dd. No live deployment
or production traffic is involved.

Linux x64 verification used dd `36fc2e6`, its Rust pin `dd42e745`, Rust
main `6946bfe6`, and the Goose worker changes on this branch. All five
Wasm service tests passed with each of the four configurations. The pin
also ran the JavaScript control. The local dd_v8 counts were four on the
pin, three on each standard C library and five on the keyed Goose library.
The separate Nehalem test rejected required keys and opened an ordinary
Store. The system loader required a newer CPU, so this check used a
baseline Linux client and guest sysroot.

#### Comparing guest compilers and keyed execution

```sh
python3 -B scripts/check_dd_workers.py "$DD_REPO" --require-mpk
```

The [driver](../scripts/check_dd_workers.py) uses a private archive of a trusted dd
checkout. It first runs five unmodified `dd_v8` tests against the stock worker
compiler. It then replaces the worker module compiler in that archive with a
[test adapter](../tests/fixtures/dd/compile.rs.in). Each guest image must be a
fresh x64 ELF produced by Goose and loaded by the Rust host with a distinct version.
The stock run also exercises the isolate's JS memory budget separately.
That test does not compile a guest. Omit `--require-mpk` to skip the configurations
that require hardware keys.

On Linux x64 at dd `36fc2e6`, all five passed in each configuration, including a third
run that required hardware MPK and checked the Engine's active status. The tests cover
pure Wasm requests, host logging, hibernation and wake with retained state, cross-thread
termination of a spinning worker, JS memory and globals, shared and private memory
views through growth and imported memory after wake. The host still uses dd's pinned
Rust `wtime-aot-host` 0.9.1 (`dd42e745`) and Scriptw `a52c0865`. It owns signal
handling, host memory accounting and snapshots. This check does not migrate dd or
enable MPK in deployed services.

The driver then takes the exact `pure_wasm_handle_test_module` bytes saved by
the adapter and recompiles them with fuel for the [Goose Store](../src/test_dd_worker.goose).
The guest logs the request and returns `1T:alpha`. Restoring its snapshot
into a fresh Store fails with a 65,535-byte limit and succeeds with 65,536
bytes. The guest returns `2T:beta` after restore. A fuel yield lets the owner
cancel `SPIN`, and a fresh tenant starts at `1T:alpha`. The required-key run
holds a peer lease and reuses the remaining key across all five Stores. It
also checks that a guest fault after restore resolves to `dd_handle` and
leaves the worker ready for the second request. A separate run uses the
runner's deadline thread to interrupt `SPIN` during synchronous execution.
The test checks the loop counter in guest memory to establish that the loop
ran before the interrupt. The replay uses Goose's in-memory snapshot. The
original Rust-host test covers `DDPW0001` compression and termination via
the dd runtime handle.

A separate exchange case copies the original request flow in the archive
and inserts one request between hibernation and wake. It requires the
`zstd` command and a current `build/libwtime_c_api.so`. The
[test bridge](../scripts/check_dd_snapshot.py) verifies the dd envelope
digest and length, decompresses the payload and passes it to Goose through
the C API. Goose compiles the original Wasm, rebinds the two callbacks,
restores the Store, serves a request and captures a new snapshot. The
bridge packages the result for dd's original wake implementation.
On Linux x64 the three successive responses were `1T:alpha` on dd,
`2T:goose` on Goose and `3T:beta` on dd. This checks the worker's
counter and memory across processes. Compression belongs to the test
bridge. The exchange does not exercise JS objects or establish isolation
between mutually hostile tenants.

### Scalar, SIMD and bulk memory

On Linux x64, run `python3 -B scripts/check_memory.py /path/to/rust-checkout`. The [adapter](../scripts/check_memory.py) runs 29 all-feature Rust tests from p025 through p028 and p063, plus the default library's t046 cancellation test. The [Goose harness](../src/test_memory_api.goose) reads the same Wasm fixtures and checks the observable results on the default engine. The [Store diagnostics](#decoded-store-diagnostics) check scalar, vector, shared and bulk events in Goose. The optional reference executor still runs only on Rust.

- Integer checks cover wrapping arithmetic, bitwise operations, shifts, comparisons and unary operations at both widths. The full 64 KiB image changes at fuel budgets 5, 10 and 15. The call returns 42 at budget 17.
- Scalar reads cover signed and unsigned extension, unaligned addresses, NaN payloads, independent host copies, shared imports, custom pages and 64-bit address overflow.
- p063 binds one module with two memories, swaps them and aliases both imports to the same memory. A nested call grows the first memory and writes 77 at offset 65,536. The caller reads that byte after the host callback returns. The second memory stays unchanged. A shared import and an atomic access followed by scalar float loads are checked separately.
- The [cursor comparison](#charged-instruction-snapshots) adds 161 p063 cases covering 14 loads, 30 store images, a prior write followed by a trap, cancellation, and three memory access patterns at sizes 0, 17 and 1,024. It checks full pages and the data visible before each charged instruction. The earlier p043 cases cover memory64 and one-byte pages.
- SIMD checks compare all 16 bytes of each result and the full page after loads and traps. The inputs include signed extension, splats, zero extension, nonzero lane indices and a shared import.
- Bulk checks compare source and destination images, including overlapping copies, a three-chunk copy of 131,089 bytes, a 1 MiB fill, zero-length operations and failed range checks. Two objects copied to another table remain live after clearing the source and are reclaimed after clearing the destination.

Two imports of one shared memory have separate Store addresses. Previously a 100,000-byte copy from offset zero to one produced 7 instead of 36 at offset two. The interpreter now checks both ranges before writing, chooses direction from the offsets and reads each shared chunk before writing it. Both handles see the expected 128 KiB image in both directions.

The interpreter checks cancellation between 64 KiB chunks. The harness sets `bulk_cancel_after` to 65,536 on a fresh Store to trigger cancellation deterministically after a chunk commits. A fill leaves bytes 65,535 and 65,536 at 42 and 0. A separate Goose check verifies that a reverse copy commits the last chunk first. Both operations complete after resetting cancellation. This checks the state at a chunk boundary. [T045](#cross-store-memory-and-embedding-interactions) also interrupts two running loops from another thread. Cancellation from another thread at a specific copy boundary remains unverified.

### Canonical types and Store limits

Run `python3 -B scripts/check_registry.py /path/to/rust-checkout` on Linux x64. The [comparison](../scripts/check_registry.py) runs eight Rust canonical type tests and nine Store, arena and linker tests. It compares 1,491 compilation outcomes and 51 host and guest results with the default Rust library. The byte thresholds have been checked on x64 only.

- [Type identity](../src/test_canonical.goose) covers cross-engine IDs, a 50,000-entry parent chain, exact subtyping, descriptor links and collisions. The public comparison compiles 17 type sections at different work limits. It retries definitions in the same engine after a rejected group to check how many identities and bytes remain.
- [Store handles](../src/test_hosts.goose) cover the feature dependencies, exact imports, table and object budgets, generation reuse and permanent retirement after generation exhaustion. The Rust t036 test removes a global from a private arena. Goose checks the same live-object budget by collecting the first of two external references, reusing its slot and creating a global after collection. Goose has no individual global removal operation.
- The runtime enforces `max_memory_pages` for both one-byte and 64 KiB pages. With a four-page limit, growing a three-page memory twice by one page now returns 3 and then −1, leaving the size at four. The shared memory directory allows up to 4 TiB of logical memory. A declared maximum above this can still be valid if its byte count fits in 64 bits. Linux shared views retain their separate 4 GiB mapping limit.
- Shared host reads distinguish an overflowing address from a range past the memory end. Writes use the common bounds diagnostic. The comparison includes zero-length accesses, the last byte, and a read and write at the largest 64-bit offset.

### Sparse linear memory

`scripts/check_memory.py` also runs all 12 `linear::tests` controls from Rust and the [Goose storage checks](../src/test_linear.goose). The sparse backing tests explicitly allow one page per byte up to the 4 GiB byte budget. The checks cover untouched 4 GiB memory, end-of-memory empty accesses, cross-page reads and writes, overlapping copies, zero fills, growth failure, partial pages and migration from dense to sparse storage.

- A one-byte write to a one-byte sparse memory previously allocated 65,536 bytes of page data. It now allocates one. Growing a written page by one byte at a time to 65,536 bytes changed its capacity 16 times. The Rust test allows 17. These counts measure logical backing lengths, excluding container capacity and metadata.
- A zero-valued 32-bit store and a zero-valued 64-bit store on two untouched pages previously allocated 131,072 bytes together. They now allocate zero. Zero stores still clear existing data.
- The Store packs written pages in allocation order. Extending an earlier partial page may move later pages. The rollback test interleaves imported and private writes, grows a partial page twice and checks all 71 pages of a second imported memory after removing the private one.

The two runtimes choose different times to switch storage layouts. Goose can start memory zero dense up to 1 MiB. Rust can promote a sparse memory up to 64 MiB. The checks compare contents after growth beyond both limits. Rust's page iterator, explicit promotion API and recoverable allocator failures have no direct equivalents here. The native Store comparison also runs 31 custom-page actions, including four traps, on both implementations.

### Compiled modules in native workers

On Linux x64, run `python3 -B scripts/check_shared_workers.py /path/to/rust-checkout` after building the reference conformance runner. The [module worker test](../src/test_module_workers.goose) covers the default T035 library test and the all-feature P134 shared module case. Both passed against Rust `2fe6f48`. Compiling the same empty module twice yields the same source length. Two native threads instantiate the first handle and observe empty exports. An unrelated engine with the same module index rejects it.

The second case uses the original direct-call module, compiled after another copy to exercise nonzero pool offsets. The workers meet at a barrier and each make 20 calls with a 100-unit fuel allowance per invocation. Inputs 21 and 37 produce 66 and 114. Each worker reads its own input from private memory after every call. The test checks that foreign function handles fail, a worker-local compilation cannot extend the inherited handle range, and a failed worker discards partial results before a successful retry.

Use [`runtime.module_workers`](../src/runtime/module_workers.goose) with the private Linux host linker and `parallel=True`. Call `dispatch_module_worker` at entry before the generic memory worker dispatch. The callback receives a local Engine, the parent module handle, a zero-based lane and the caller’s integer tag. It creates its own Store and returns a nonnegative result or a negative failure. `run_module_workers` joins every started thread and returns successful results in lane order.

The parent retains an immutable image of the validated definition pools until all workers join. Each worker copies those arrays without reading the original file, decoding or validating again. The copies include the other modules in the pool to preserve absolute indices. This costs a copy per worker plus the parent image. Each thread builds its own control, Decoded and register caches. The test checks isolation and results, leaving shared cache publication and the Rust Store’s `Send + Sync` guarantee open.

### Cross-Store memory and embedding interactions

On Linux x64, run `python3 -B scripts/check_interactions.py /path/to/rust-checkout`. The [adapter](../scripts/check_interactions.py) runs the seven original `interactions.rs` tests at `2fe6f48`, then records their 11 Wasm modules by instrumenting the Rust encoder in a temporary directory. The [Goose harness](../src/test_interactions.goose) uses these bytes for the corresponding Store assertions. They cover collection with constructor operands and suspended descriptors, exact compact imports through guest and host providers, continuation binding and consumption, prompt selection, exception unwinding, nominal suspension types and shared memory64 with one-byte pages. The host checks empty saved continuation buffers and zero live objects after collection. Rust checks its own continuation byte counter.

Inside `with_view_store`, call `share_memory` on a shared memory export. The first call moves its current contents to a Linux shared mapping. `import_shared_memory` adds a second handle in that Store and charges the backing bytes once. `with_imported_memory` supplies a fresh Store and a Store-local handle during a callback. After the creating Store returns, `with_retained_memory` can still borrow the region through its `MemoryViews` owner. The owner releases its mappings with `close_memory_views`. The interaction tests check that a native worker reads 12, writes 100 and the guest sees 100. Additional checks cover flat and sparse storage, private memory rejection, cross-engine rejection, growth under the owner's Store budget, a cross-page write and an expired handle.

For the concurrent tests, build `cargo build --locked -p wtime-conformance` in the reference checkout. Then run `python3 -B scripts/check_shared_workers.py /path/to/rust-checkout` here. The [adapter](../scripts/check_shared_workers.py) runs 12 Rust library tests covering shared memory, t134, t037 and t045, then builds the [Goose counterparts](../src/test_shared_workers.goose) using the [guest fixture](../tests/fixtures/interactions/shared-workers.wat) encoded by Rust. Rust exercises its internal shared-memory API. The Goose checks combine direct backing operations with guest instructions and assert that the worker has the same process ID and a different thread ID. The tests cover the following cases.

- The T045 test signals the parent from inside an infinite loop. It runs both the original unconditional branch in the general interpreter and a conditional branch in the register interpreter. Previously, both workers kept running after cancellation until the test harness timed out. Both now report `execution cancelled`, discard frames and roots, reject a second invocation until reset and complete a host call after reset.
- Four workers issue 1,000 guest atomic additions each. Eight workers exercise adjacent byte lanes, halfword compare-exchange, 32-bit additions and subtractions, and ordinary writes over 500 iterations each.
- Four workers probe the last visible word 1,000 times each while another grows the memory from one to eight pages and writes across all seven boundaries. The guest observes eight pages and rejects further growth.
- Two memories participate in 100 store-buffering rounds and a fence visibility test. Atomic traps distinguish misalignment from an out-of-bounds address.
- Wait and notify cover timeout, value mismatch, cancellation, separate addresses, separate memories, 20 counted notification rounds with both wait widths and 200 races between registration and notification. An additional three-waiter case checks arrival order after the first waiter leaves.

A Store initialized with `init_memory_worker` polls the native cancellation flag at invocation and bulk operation boundaries. By default it checks again every 1,024 interpreter dispatches. A caller-supplied quantum controls the interval when present. Atomic waits check the same flag and report `execution cancelled during atomic wait`. Calling `store_reset_cancellation` on that worker clears both the Store flag and the native flag. This covers Linux x64 memory workers. It does not provide cross-thread cancellation for arbitrary Stores.

The private Linux x64 host linker provides `spawn_memory_worker`, `cancel_memory_worker` and `join_memory_worker` through [memory views](../src/runtime/memory_views.goose). Hosts call `dispatch_memory_worker` first in `main`. Workers initialize a separate Engine pool with the same configuration, call `init_memory_worker` and import up to two mappings by slot. The native entry initializes a fresh Goose instance for each thread. Atomic updates use an aligned 64-bit compare-exchange loop and mask the requested lane. Each blocked thread has one queue node. The same lock covers the value check, registration and notification. Linux futex waits check for cancellation at intervals of at most 5 ms. Bounds checks and `memory.size` consult the published length. Call `sync_shared_memory` to refresh the owner's local accounting after growth.

The scoped API supports mappings up to 4 GiB. Keep the owner alive until all borrows finish. Close cancels pending waits and joins outstanding workers, so callers must arrange their own termination for other long-running work. Remapping requires all workers to have joined. Rust can keep an independent clone alive after the mapping owner is gone. The memory worker API takes its configuration and compiles modules separately. The [module worker API](#compiled-modules-in-native-workers) supplies compiled definitions to threads with independent Stores. The WAST scheduler and the WASI interpreter fallback use cooperative execution.

These host ports exercise the interpreter Store. The [native collector](#native-gc-stack-maps-on-linux-x64) has separate tests.

The remaining compiler test needs external Scriptw files. Add `--scriptw-dir DIR` to the comparison to run it separately with both compilers. It loads the runtime and program into one Rust Engine and checks the exports without instantiating or executing the guests. Both producers passed with these inputs. CI reports a skip when no directory is supplied.

| Input | Bytes | SHA-256 |
| --- | ---: | --- |
| `smoke.wasm` | 56,594 | `33b9cc4f70e7794eea05e65cf6610aa541cbe94b9fb1ca461188629bd1e77e7c` |
| `smoke.wasm.runtime.wasm` | 38,415,949 | `f0511474acdc801daaada4d8b1c3466fbd56043473eb1324e130d27b88aae617` |

The previous Linux x64 runner divided a 16 GiB reservation among 540 Goose regions plus the stack. One region could not hold even the raw runtime input. The private `wtime-run` host now reserves 512 GiB of sparse virtual address space. Linux commits memory as the program touches pages. A process address space limit below that reservation can prevent startup. Guest memory limits and the public AOT compiler are unchanged. The [precompiled comparison](../scripts/check_precompiled.py) also runs a generated guest with a 40 MiB custom section on both compilers and both hosts.

Both array tests originally failed to compile for Goose. They check every element of i8, i16, i32, i64 and v128 arrays. Construction and fill cover lengths 0 through 35. Copy covers lengths 0 through 65 with overlapping ranges and distinct arrays. The [linked vector fixture](../tests/fixtures/precompiled/gc-vector.wat) also checks alignment, initialization and mutation of vector fields across two modules.

The [validator](../src/validate/validator.goose) records traced reference slots before calls and allocations. The [emitter](../src/aot/store_object.goose) publishes compact V3 stack maps in the Store descriptor. A moving collector can update live locals and suspended operands, including across a change in tail-call argument width. The [nested test](../tests/fixtures/c-api/gc-roots.wat) forces collection with 20,000 allocations in a 64 KiB initial heap. Both compilers return 40,044. The original large-frame test checks 2,300 roots through minor and major collections. The [write barrier](../src/aot/store_gc.goose) marks the card containing an old object’s header on reference writes, including bulk writes. Before this change the generational and snapshot tests read 8,186 and 10,921 where they expected 333 and 9,001. Both now pass.

The original register relocation test now passes, including nested calls, a callback that re-enters Wasm and a catch after moving collection. Another test checks exceptions thrown by the host and guest, including an uncaught payload containing a live struct.

Reversing all five definitions in the nested test initially failed because compilation still consumed root maps in source order. The emitter now looks up each reordered function’s first map by instruction index. The test passes in both orders.

The original integer spill test now passes both instruction selection and numerical checks. The [entry bridge](../src/aot/store_calls.goose) pushes long lists of uniform integer arguments in a loop. The [straight-line leaf emitter](../src/aot/store_integer.goose) retains intermediates in registers and reads arguments directly from the incoming stack. Unsupported operations and register pressure fall back to the general emitter. Text size fell from 4,337 to 1,362 bytes for i32 and from 4,975 to 1,549 bytes for i64. The limits are strictly below 1,586 and 1,603 bytes.

The [shared constructor](../src/aot/store_gc.goose) handles ordinary struct allocations in functions marked by a valid `squid:cold` v1 hint. In other functions with at least eight ordinary struct sites outside loops, only non-loop sites share code. This uses the decoded instruction count for those sites. Rust also considers allocation batches in its intermediate representation. Descriptor-bearing constructors still use inline code. The collector sees the original Wasm allocation PC and roots even when the constructor calls back into the host.

The original fixed allocation test now passes. The cold function uses six calls and the larger function uses thirteen. Module text shrank from 1,705 to 719 bytes and from 3,081 to 1,012 bytes respectively. These are the host’s guest text ranges. Host trampolines, including the shared callback bridge, are separate. The test checks a minor collection, a forced collection, out-of-memory unwinding and reuse. The nested roots test also checks that unknown versions and truncated hints have no effect.

The [Linux x64 Goose collector](../src/wasi/store_collect.goose) compacts reachable objects into a separate sparse mapping inside one 8 GiB compressed-reference window. The allocation limit starts at 4 MiB or the smaller configured limit. If collection leaves insufficient room for the request, the limit doubles or grows to fit the live bytes and the request, subject to the heap cap. Neither the stack nor the compression base moves. On a slow allocation the guest parks at its mapped return address. The host reads compact or wide maps, including saved register locations. It traces guest stack segments, globals, tables, passive element buffers and typed exception payloads. A temporary copy holds each reachable object once. Root updates wait until the entire graph and the pending allocation fit. References inside objects stay compressed. The C embedding path mirrors the instance context and stack into Goose memory for the walk.

Run the [native GC comparison](../scripts/check_native_arrays.py) with both C libraries.

```sh
python3 -B scripts/check_native_arrays.py --exchange --conformance build/wtime-conformance \
  --library build/libwtime_c_api.so \
  --library "$RUST/tools/wtime-c-api/target/debug/libwtime_c_api.so"
```

The [nested test](../tests/fixtures/c-api/gc-roots.wat) returns 2,400,044 after 1,200,000 allocations and 40,044 on a second call. The [exception test](../tests/fixtures/c-api/gc-moving.wat) collects during instantiation, preserves a vector and a managed reference across 5,000 subsequent throws and 600 allocations of 64,000 bytes, traps an oversized request and succeeds on the same instance afterward. The [continuation test](../tests/fixtures/c-api/gc-continuation.wat) parks a worker with a live struct, collects, binds a vector and a second struct in two steps, collects again and resumes. The worker triggers another collection before reading both objects. The [growth test](../tests/fixtures/c-api/gc-growth.wat) holds two arrays live across allocation, checks both ends, rejects an oversized request and reads the old root again. Both libraries ran all 24 calls with images from each compiler. They exchanged snapshots with a 10 MiB live array and allocated two 12 MiB arrays after restore. The [linked component](../tests/fixtures/precompiled/gc-moving.wat) exercises a cyclic structure, an object reachable only through a table and array, and a caller-local object across a call to another image. Its minimum successful fuel is 2,426 with both compilers. When `wtime-run` selects the interpreter, it triggers collection while constructor operands are still on the stack. Embedders retain explicit control over interpreter collection.

The [native component host](../src/component/native.goose) accepts scoped numeric struct roots in `native_weak_edge`. Without a value, a weak handle names a target only while both its owner and the target are reachable. With a value, a live owner and key keep that value alive. Use `with_native_weak` to hold the result through a callback. Collection resolves these dependencies alongside objects and continuation roots before publishing any changes. The [host callback comparison](../scripts/check_native_exceptions.py) exercises a reverse chain over six collections, release of the first key and stale handle rejection on slot reuse.

Call `register_native_weak_table(inst, root)` on a pinned, mutable array of nullable managed reference pairs. The registration does not root the table. The collector reads current entries on each collection and follows a value when the key is live. It clears dead pairs only after exhausting the object and continuation queues. The [registered array fixture](../tests/fixtures/c-api/gc-weak-table.wat) in [the native host checks](../scripts/check_native_exceptions.py) tests a reverse chain, an unreachable cycle, an i31 key, repeated registration, three moves and release of the final strong key. Both Rust and Goose images run on the Goose host. The original Rust Store test also covers host externref destruction.

The ordinary Linux x64 C Store permits up to 3 GiB less one page of managed data. It reserves about 6 GiB of virtual address space per native GC instance for aligned compressed references. Collection above 64 MiB uses a temporary native mapping up to 1.5 times the allocated span. Only the live bytes and touched forwarding pages need backing. The keyed worker and configured engine budgets are unchanged. Snapshot staging and restore still limit the heap to 256 MiB, including as yet uncollected data at capture. Add `--growth-mib 140` or `--growth-mib 1088` to the array comparison above on a host with several GiB free. Each run checks 27 calls, including a boxed array reference across growth, oversized allocation failure, readback and subsequent reuse.

Generational collection, host external finalizers and weak snapshot exchange remain open. Constant initializer expressions and external reference boxing in Goose code do not request collection. Very large projections can exceed the compiler’s map budget and retain checked allocation failure. Mixed-compiler stacks with references held in registers across host re-entry remain unverified. Fuel is estimated from decoded operations. An earlier version of the linked fixture used a local constructor that Rust could defer across a branch. Recognizing the deferred allocation reduced its minimum fuel from 2,424 to 2,423, matching Rust. The committed test uses a peer to construct the object so it must be live throughout collection.

### Seeded AOT comparison on Linux x64

Run `python3 -B scripts/check_native_seeds.py "$RUST" --wtime-aot "$WTIME_AOT_BIN"` with Rust `2fe6f48`. The [adapter](../scripts/check_native_seeds.py) runs the original `aot_diff_fuzz.rs` tests with their optimization profiles, tier comparison, negative controls and AArch64 compile checks. It also invokes the original Python batch driver at seed 500 for five rounds. CI checks the case counts and every result in both runs.

On Linux x64, both Stores execute images from Rust and Goose. The [Goose client](../src/test_memory_links.goose) reads exported numeric globals and hashes the full current length of each exported memory after the call, including after a trap or uncaught exception. The [test adapter](../tests/fixtures/precompiled/seed_store.rs.in) converts raw values, exception fields and trap categories into the original Rust comparator's types. An unknown outcome or unsupported value fails the check.

Both Stores matched the decoded reference for 56/56 generated cases, 35/35 separate batch cases and 3/3 additional state checks covering a return, a trap and an exception. The generated inputs cover scalar, multi-memory, SIMD, GC descriptor, exception, atomic and continuation operations. Incremental mark and sweep checks during the call run on Rust's Store with both producers. Goose's Store uses its own moving collector. The AArch64 compile checks exercise Rust only.

### Compiling stack switching on Linux x64

The [x64 compiler](../src/aot/store_cont.goose) emits the seven continuation instructions through the Store callback at offset 240. The payload starts with the suspended return address. The compiler saves registers in the order expected by the collector, records operand and local reference slots, and keeps each vector’s two words together. Resume handlers receive the global tag ID, carried values and a fresh continuation handle. A handle needs eight bytes in a managed object and must survive collection without being interpreted as a compressed object pointer.

Run the [original Store comparison](#native-gc-stack-maps-on-linux-x64) to exercise these images on the Rust host. The initial result was 22/28. Correct handle widths and tracing fixed three failures involving globals, tables, structs and snapshots. Passing `--fuel` to compile both metered guests fixed one more. The second needed the Store’s fuel refill callback and a stack map for each suspended loop or function entry. The final test uses the [Goose embedding API](../src/test_store_compile.goose) to omit the module version string while retaining the engine compatibility hash. Its disabled-feature checks use Rust’s loader to reject Goose images. The default CLI retains the standard version string.

All 28 non-benchmark cases pass with each producer, including nested suspension, multi-value results, handlers, switches, exceptions, cross-engine snapshots, host re-entry, async cancellation and moving collection. The opt-in throughput benchmark stays ignored.

The [Goose native host](../src/wasi/store_cont.goose) supports synchronous stack switching in trusted Linux x64 core images and component bundles. The caller parks its stack at the ABI callback. A fresh continuation enters its function through a matching export trampoline on a separate stack. Its default size is 2 MiB. The root entry frame retains its separate 4 MiB stack. Suspension detaches the chain of stacks up to the nearest matching handler. Resuming a handle consumes it, and its generation prevents a stale copy from referring to a reused slot. Completing a stack releases its slot immediately. Call `wcomp::collect_native_store` between guest calls to reclaim unreachable stacks. During guest execution, Stack Maps V3 omit some continuation references. The collector therefore retains every stack until an idle collection or teardown.

Idle collection follows continuations through globals, tables, pinned objects, structs, arrays, exception payloads, bound arguments and other suspended stacks. It checks the full handle generation when scanning a suspended stack conservatively. An integer with exactly the same bits as a live handle can retain that handle. The [comparison](../scripts/check_native_continuations.py) uses the original Rust discard fixture. Each of eight calls discards a stack and leaves zero active after collection. A separate run retains four of six stacks through repeated collections. Resuming the global, table, pinned struct and bound argument returns 101, 202, 303 and 404 respectively. The C API has no explicit idle collection call. Dropping its Store releases any abandoned stacks.

Run `python3 -B scripts/check_native_continuations.py --rust-store "$RUST" --wtime-aot "$WTIME_AOT_BIN"` with the same C libraries as the native memory comparison. Both compilers built all 47 modules in the four locked stack-switching scripts and rejected 65 invalid inputs. The [comparison](../scripts/check_native_continuations.py) uses a separate provider for the two spectest print functions. The synchronous Stores passed 26 returns, 11 traps, five uncaught exceptions and five unhandled suspensions with each compiler’s output. This API reports unhandled suspensions as “unhandled exception” and uses “null reference” for both null function and continuation handles. The client splits the longest script into independent groups to fit its memory budget. The generator, scheduler and clients still share a Store.

All four combinations also passed 28 calls from nine original Rust fixtures, including nested suspension, vectors, 20 parameters, 18 results, ten handlers and two 1,000-yield loops. These calls check values and errors. The test client uses an opaque token to check external reference identity. The [native polling test](../src/test_native_poll.goose) also runs the original cancellation guest from both compilers on the Goose host. It checks fuel yields, cancellation during a nested host call and during a guest loop, stack reclamation and peer reuse. The Rust future destructor assertion and part of the continuation snapshot checks remain specific to the Rust host.

A synchronous native host import can call `wcomp::collect_native_caller` while the guest is parked. The collector walks the caller chain and the active and suspended stacks. For a partially applied continuation, it traces the reference offsets from the original signature through the bound prefix. The C library uses the same tracing code on allocation pressure. A failed walk leaves the saved registers and bound values in place.

Four original Rust tests run through the [Goose native linker client](../src/test_memory_links.goose) with host callbacks that force full collection. Both compilers’ images passed 21 calls and 24 collections each. The relocation case returns 860 with four collections, including one on the resumed worker’s stack. The cross-module case also passed all 16 calls with a Rust caller and Goose callee and all 16 with the compilers reversed. These tests exercise full collection. The Rust host also tests incremental marking.

The [Linux x64 C library](../src/c_api/fibers.goose) stores continuation metadata privately in the instance slot between calls. It uses the same scheduler as the native command runner. With either compiler’s images, both C libraries passed all 28 scalar calls and the [lifetime test](../tests/fixtures/c-api/continuation-lifetime.wat). The test suspends on two Stores, binds arguments in separate calls, checks that a handle can only be consumed once and tears down one Store with a live stack before resuming the other.

The [continuation comparison](../scripts/check_native_continuations.py) also
passes live C Store handles between two Linux threads. The source thread
waits until the destination thread returns before accessing that Store
again. Both producers and both C hosts preserve parked guest continuations,
return 42 and 132 after binding on another thread, report a consumed handle
on a repeated resume and reclaim an abandoned continuation. This covers
exclusive handoff between completed calls. Rust `CallAsync` is thread-bound.
On Linux x64 the [Goose component host](../src/component/native.goose)
provides `with_native_owner(s,inst,run)` for the same exclusive handoff.
Build the trusted command with memory views. The main thread lends its
command stack and linked instance to a joined worker for the duration of
`run()`. The previous owner waits on a separate stack. The worker runs
callbacks, retains the Store's epoch registration, checks access to its
leased key and returns the stack even on a guest trap. Only the original
thread manages the pool. Finish async polls on the worker that started
them. A parked call prevents handoff. Abandoning one inside the callback
tears down the native instance on that worker and returns a host error.

Run `python3 -B scripts/check_store_original.py "$RUST"`. The
[epoch test](../src/test_native_epoch.goose) compares Linux thread IDs in
the callback, interrupts a running loop on the new owner and reuses the
Store on the original thread. The [key test](../src/test_protection_keys.goose)
covers ordinary and keyed handoffs, including a different worker host mask,
callback suspension, resumption, a trap, abandonment and parent reuse.
The Rust producer can inline the faulting read into `resume_read`.
The test checks the reported instruction in the corresponding function.
These cases use both Rust and Goose images. The API does not move a
live Rust future or run two owners concurrently.

With a two-stack pool, the C libraries reject a third nested stack and a second Store attempting to use both occupied slots. Both resume the original pair to 42 and return capacity on Store teardown. The trusted Goose client checks the same guest across an idle collection. A second guest performs 1,000 yields twice with a 64 KiB stack. Each call leaves zero active stacks and one reusable mapping. The client verifies that all guest bytes and both transfer buffers are clear, apart from the two free-list words that are reset on checkout.

Four additional calls from two original Rust fixtures exercise partial application, host callbacks and throwing a managed object into a suspended function. Both libraries produced the expected values and five callback events. The C callback records requests for collection. The public C API has no way to force a collection. Direct provider links with continuations remain open.

Two original guests exercise [snapshot capture and restore](../src/c_api/snapshot.goose) on both C libraries. An idle instance with an empty managed heap, no live continuation handles and null reference globals uses the scalar layout. Both hosts reject capture and restore during suspension with the same diagnostics. After a rejected restore, the counter is still 10 and the worker returns 42. Restoring after completion changes the counter to 999. The separate Rust assertion that a rooted box remains accessible across rejection requires a host reference API beyond the scalar C calls.

Three more guests exercise [continuation snapshot relocation](../src/c_api/cont_snapshot.goose). For each producer, both hosts restore each other’s unmodified bytes in a fresh Engine, replace an existing binding, resume it, restore a consumed handle and reject reuse. Restoring the earlier snapshot makes the original binding usable again. The [bound guest](../tests/fixtures/c-api/continuation-bound.wat) includes scalar and SIMD arguments. Its bound and consumed snapshots measure 4,143 and 4,086 bytes. After checking the checksum, the comparison excludes the process-specific heap base and digest. The [nested guest](../tests/fixtures/c-api/continuation-nested.wat) binds another continuation and a function reference. Both hosts reject a future generation or an incompatible continuation type on the original Rust fixture without replacing the destination state.

The [table guest](../tests/fixtures/c-api/continuation-tables.wat) has no global holding the continuation. Both libraries restore a shorter table over a longer one, clear a slot filled since capture, resolve a function in the destination Engine and resume to 42. The [core guest](../tests/fixtures/c-api/core.wat) separately restores a function table before and after growth. Fifteen C snapshot cases run per compiler.

The [managed snapshot comparison](../scripts/check_native_snapshots.py) uses the Wasm from Rust’s `snapshot_preserves_unstarted_continuations_with_bound_refs_and_cross_engine_wire`. The C interface cannot supply the Rust host’s external payload codec, so a guest wrapper externalizes the i31 value 50 and reads it back inside Wasm. Each host restores the other’s snapshot, including a 112-byte heap. A global, a table, a struct and an array each retain a continuation bound to a separate box, an inner continuation, a function reference and the externalized value. After 600,000 allocations, the four resumes and a generator return 1,598 in total. Restoring again with another input returns 1,638. The separate consumed handle still traps. This leaves Rust’s explicit external payload codec, extra host roots and incremental collection untested in the C path.

For each producer, both hosts deserialize and restore the other host’s unmodified bytes. The two-stack guest produces 4,065 bytes. The comparison verifies each checksum and compares the fields apart from the source heap base and checksum. The Rust host can record a process-specific old-space address even when the heap is empty.

The [CLI comparison](../scripts/check_precompiled.py) also checks a guest that suspends during initialization and resumes in `_start`. The resumed worker grows memory and calls WASI `args_sizes_get` on its new page. This passed with both compilers and both hosts.

### Native wide arithmetic and custom pages on Linux x64

The [native memory comparison](#native-multi-memory-on-linux-x64) also runs five hash-locked proposal scripts. It uses `wtime-conformance encode` for operations missing in WABT 1.0.42. Each compiler built both wide arithmetic modules and rejected eight invalid inputs. Both Stores and C libraries verified both halves of all 99 add, subtract and multiply results from each compiler, including the overlong opcode encodings.

Both Stores passed 27 returns, four bounds traps and two rejected imports from the custom page scripts with each compiler’s output. The C libraries passed all 31 calls. The C interface omits memory imports. Both compilers rejected 20 invalid binaries. Four text cases run separately in the interpreter. Eight maximum-size definitions are compile-only. Across 23 valid inputs Goose compiled all 23 and Rust compiled 21. Rust rejects two maximum-size memory64 definitions with one-byte pages because the x64 compiler caps the page count at 2^48.

The [metadata writer](../src/aot/store_encode.goose) appends the ABI 5 `PS01` directory in memory index order when any memory uses byte pages. Growth checks limits in the defining memory’s units. Both native hosts keep byte lengths separate from OS page boundaries. The [snapshot fixture](../tests/fixtures/c-api/snapshot.c) restores a four-byte memory into a three-byte destination and clears a later write when restoring the shorter image. The [standalone guest](../tests/fixtures/c-api/byte-pages.wat) grows from three bytes to 4,097 bytes and traps on the first invalid load with and without guard pages.

### Native exceptions on Linux x64

The [x64 Store emitter](../src/aot/store_exceptions.goose) supports `throw`, `throw_ref` and all four `try_table` clause kinds. Each tag definition has a distinct Store identity. The [linker](../src/component/native.goose) checks the canonical signature of a tag import and preserves identity through aliases. The Store uses status 255 to unwind guest exceptions across calls. A tail transfer bypasses the caller’s handlers. Traps bypass all handlers.

Use the same checkout and C library as in the descriptor comparison below.

```sh
python3 -B scripts/check_native_exceptions.py --rust-store "$RUST" --goosew "$GOOSEW" \
  --wtime-aot "$WTIME_AOT_BIN"
```

The [comparison](../scripts/check_native_exceptions.py) encodes all four locked scripts. Each compiler built 14 inputs including two rejected at link time, rejected 14 invalid binaries and accepted two result-bearing tags allowed by stack switching. The conformance runner handles two malformed text cases. Both Stores passed 50 returns, 18 uncaught exceptions, two ordinary traps and two rejected links with each compiler’s output. The same checks passed after swapping the provider of an imported throwing function and tag between compilers.

The [Linux callback](../src/aot/x64_store_host.goose) allocates stable records in 64 KiB slabs released at teardown. The [lifetime test](../tests/fixtures/c-api/exception-lifetime.wast) saves an exception containing a vector, throws 20,000 more and rethrows the original twice. Both Stores and C libraries passed with each compiler’s output. The native ABI maps throwing a null reference to an indirect call type mismatch. Both Stores and both C libraries report an uncaught exception with its hexadecimal identity. The C snapshot path rejects frames with live exception storage.

After a native export or initializer throws, call `wcomp::take_pending_exception(inst)` to take the outstanding record once. An intervening successful call leaves it available. A new uncaught exception replaces the pending one. `wcomp::native_exception_tag` returns the Store tag ID, and `wcomp::native_exception_field` reads numeric and vector fields. Use `wcomp::with_exception_reference` to hold a managed field in a root slot for the duration of a callback. Collection updates the slot and the exception record. Handles are local to the native instance and expire at teardown. Function, continuation and exception reference fields still need typed accessors.

The [native Store test](../src/test_memory_links.goose) reads the original Rust `check_cross_module_exceptions` guest's imported tag, integer 9 and boxed 90 across two collections. The test supplies the throwing import three ways. A linked guest throws directly. A Goose host rethrows a guest record with `wcomp::throw_native_exception`. Another host creates a struct using `wcomp::with_native_struct`, forces the collector to relocate it and passes the updated root slot to `wcomp::throw_native_values`. Each returns 707 for input 7. A host-created vector throw also runs with and without a handler. The same guest also runs alone. After mapping the module, call `wcomp::new_native_tag(inst,module_id,import_index)` with the original zero-based declaration index across all imports. Publish the returned Store ID with `wrt::store_define_link` as a tag before binding the guest. The constructor rejects a function import without consuming an ID. A second allocation of the same signature creates a distinct identity. Rebinding the import to that identity leaves throws from the first tag uncaught. Host construction currently requires a mapped import signature. Host struct construction currently covers numeric fields, including packed integers and vectors, without custom descriptors. Struct arguments require an exact canonical type match.

A second check takes a vector payload, churns through 20,000 caught throws and verifies all four lanes. To test interoperability, each compiler builds a thrower and catcher. The catcher computes ten times lane zero plus lane three on the vector [1, 2, 3, 4]. Both directions on both Stores returned 32 before fixing the reversed halves and 14 afterward. Rebuild previously generated Goose images that throw or catch vectors.

### Native custom descriptors on Linux x64

The [Store compiler](../src/aot/store_gc.goose) supports all seven custom descriptor operations. A struct with a descriptor stores a compressed reference in the first slot after its header. The compiler records that reference as a live operand until allocation finishes so a collecting host can relocate it. Exact heap types retain their canonical identity across globals, tables, functions and casts.

Run the [native comparison](../scripts/check_native_descriptors.py) with the pinned Rust checkout, its debug C library and the locked conformance corpus available locally. It uses Rust’s original fixture builder and builds the reference CLI to check expected results.

```sh
python3 -B scripts/check_native_descriptors.py --rust-store "$RUST" --goosew "$GOOSEW" \
  --wtime-aot "$WTIME_AOT_BIN"
```

Of the inputs in the 11 locked scripts, both compilers compiled 62 and rejected 159 invalid binaries. The 62 include a definition without an instance, 58 successful instantiations and three initializer traps. ABI 5 cannot encode exact function imports. Both compilers reject six such inputs with matching diagnostics, blocking two definitions, three valid links and one invalid link. The conformance runner covers these and 16 text-only cases as part of its 613 checks.

Each compiler’s images passed 221 return checks, 213 runtime traps and three initializer traps on each Store. The native ABI maps null references and failed casts to an indirect call type mismatch. The test clients inspect managed results directly. The public C API still cannot return managed values. A [supplemental fixture](../tests/fixtures/c-api/exact-links.wast) checks canonical identity across different local indices, immutable global covariance, invariant mutable globals and tables, and the exact diagnostics for five failed links.

Both Stores also matched the Rust interpreter on 33 calls from the original descriptor fixture and on a 20,000-iteration stress call. The Rust host verified a collection with a 64 KiB initial copying heap. The descriptor test does not force collection on the Goose host. The original Store comparison above covers snapshot restoration and the descriptor feature gate on the Rust host.

### Native atomics on Linux x64

The [Store emitter](../src/aot/store_atomic.goose) supports all 67 atomic instructions. It checks address overflow, alignment and bounds, reloads the shared memory length after growth and uses locked updates for read-modify-write operations. Two original Rust Store tests now pass with Goose images. They cover concurrent guest updates, memory growth, host and guest notification and wait timeouts.

The [native replay](../scripts/check_native_memory.py) uses the multi-memory command below. Both compilers built five modules and rejected 93 invalid binaries from the locked `atomic.wast` script. Both native Stores and both C libraries passed all 274 actions with each compiler’s output. These include 154 checked returns, 65 actions and 55 traps. In two cases the script requires “expected shared memory” and both native implementations report “unreachable” for a wait on private memory. The native comparison checks that ABI mapping. The conformance runner checks the script directly.

The [Linux host](../src/aot/x64_store_wait.goose) shares a FIFO queue across a component’s frames. Notifications select by host address. Each waiter parks on its own futex word and polls for interruption at intervals of up to 10 ms. The [native thread test](../scripts/check_store_wait.py) checks wake counts, address isolation, mixed-width waiters, deadlines and interruption. WABT 1.0.42 cannot parse the `thread` commands in the locked `wait_notify.wast` script. The test extracts its two unchanged worker modules, supplies one shared page through a test ABI 5 loader and checks their three calls on two OS threads. Both compilers’ images passed using the Goose callbacks. This test supplies the worker threads. The [Linux x64 WASI command runner](#wasi-threads-in-core-commands) supplies its own native workers. The conformance scheduler still uses cooperative workers.

### Native tail calls on Linux x64

The [native replay](../scripts/check_native_memory.py) runs the three hash-locked Core scripts for `return_call`, `return_call_indirect` and `return_call_ref` with the same command as the multi-memory checks below. Each compiler built all 11 valid modules and rejected 46 invalid binaries. All four compiler and Store combinations passed 108 returns and 11 traps, including mutual recursion up to 1,000,001 transfers. The native ABI reports a null function as an indirect call type mismatch and an undefined table element as out-of-bounds table access. The conformance runner separately checks 11 malformed text commands.

The [Store call adapter](../src/aot/store_calls.goose) transfers the original return address and result buffer to the next target. Overflow arguments travel through the active Store’s tail argument buffer. A suspended operand-stack caller still needs an adapter to receive the results. The [linked fixture](../tests/fixtures/c-api/tail-links.wast) uses a typed tail call during initialization, then switches to a module with nine arguments for a 100,000-iteration loop. It also checks a non-null exported function reference. Both checks passed on all four combinations. The Goose host can recover a Store handle for an exported native function but still rejects unexported non-null references.

Two original Store tests now pass. One alternates between typed references and a table with nine arguments. The second runs a cross-instance loop for 100,000 and 100,001 calls and reads the suspended caller’s memory and global after each return. The comparison also replays the assertions with a Goose caller and each compiler’s callee.

### Native multi-memory on Linux x64

The [native replay](../scripts/check_native_memory.py) runs all 41 hash-locked Core multi-memory scripts. Use the same WABT and Rust C API build as for SIMD. WABT 1.0.42's default encoding preserves the import declarations. Its `--enable-all` mode can generate compact imports that both reference CLIs reject.

```sh
python3 -B scripts/check_native_memory.py --rust-store "$RUST" --goosew "$GOOSEW" \
  --wtime-aot "$WTIME_AOT_BIN" --library build/libwtime_c_api.so
```

The [Goose client](../src/test_memory_links.goose) uses the component host's native linker. Each script starts with a fresh Store and a small `spectest` provider. The [Rust client](../tests/fixtures/c-api/simd.rs.in) uses the original Rust Store. Both replay registrations, named instances, failed links and calls in source order. The 771 actions include 632 also covered by the C scalar comparison.

| Compiler | Compiled modules | Successful instantiations | Link errors | Initialization traps | Actions on each Store |
| --- | ---: | ---: | ---: | ---: | ---: |
| Rust 2fe6f48 | 115/120 | 74 | 22 | 19 | 771/771 |
| Goose | 120/120 | 78 | 22 | 20 | 771/771 |

Both compilers rejected all four invalid binaries. Rust cannot compile five independent modules with global data offsets in `data0.wast` and `data1.wast`. No later action depends on them. Each Store passed 484 returns, 49 plain invocations and 238 traps. The first lines of all 22 link diagnostics match Rust. For uninitialized elements both native hosts report an indirect call type mismatch.

Of the 83 modules in the 16 scripts outside the C comparison, Goose initially compiled 77. Supporting global data offsets and re-exported functions closed the six gaps. A failed link also consumed a frame index and caused later calls in two scripts to crash. The linker now publishes a frame only after resolving imports and allocating its memories. A separate two-page Store test verifies that a partial allocation releases the last page for a subsequent link. Trapping initialization keeps the frame alive because earlier stores and table writes to imported objects can remain visible.

### Native scalar instructions on Linux x64

The standalone compiler and the Store share the [x64 emitter](../src/aot/x64_codegen.goose). It handles overlapping memory copies, scalar comparisons, [rounding, min and max, signed and unsigned conversions](../src/aot/x64_float.goose), including trapping and saturating forms. Cache revision 9 separates x64 executables and shared objects from earlier output.

After fetching the locked Core suite, install WABT 1.0.42 for `wast2json` and `wat2wasm` and run the [native scalar comparison](../scripts/check_native_scalars.py). Only pass libraries you built and trust. Use one `--library` argument per implementation.

```sh
python3 -B scripts/check_native_scalars.py --exchange --rust-store "$RUST" --library build/libwtime_c_api.so \
  --library "$RUST/tools/wtime-c-api/target/debug/libwtime_c_api.so"
```

The comparison verifies the source hashes for 48 scripts, encodes the modules once, then executes them through the C ABI. It checks result kinds, exact bits, allowed NaN classes, trap text and subsequent memory and table contents. The initial Goose build executed 2,294 of the original 17,731 actions and blocked 15,437 at compile time. The Goose host passes 21,993 actions in 402 modules with both compilers. Both libraries reject the same 610 invalid binaries with identical diagnostic text. With `--exchange`, the test serializes each compiled module in memory and loads it through each library. The C module loader has no text input, so 97 malformed text cases remain in the regular conformance suite.

The 25 self-contained multi-memory scripts add 632 actions across 37 modules. The [native multi-memory comparison](#native-multi-memory-on-linux-x64) also checks the other 16 scripts that require imported state, registration or instantiation assertions.

A separate regression case executes 180,000 no-ops before returning one value. Reserving stack space per instruction exhausted the 4 MiB native stack. The compiler now reserves control slots and checks operand space against the validator’s maximum nesting and stack height. The long function returns 42 on both Stores.

The [segment emitter](../src/aot/store_segments.goose) shares source bounds checks and per-instance drop flags across memory, table and array instructions. The Goose host runs 154/154 actions for each memory width. On both producers’ images the default Rust C host passes 21,971 of 21,993 actions. In `memory_init64.wast` it fails to reserve address space for 21 modules with no declared maximum, blocking 22 actions. The Rust host derives its reservation from a Store limit that defaults to `usize::MAX`. The C API exposes no setting for this limit. With `--rust-store`, the harness reports this exact failure count separately for the reference library and requires all 154 actions on each producer’s images in a Rust Store with a 4 GiB limit. It leaves the original Wasm unchanged. Without this option, the Rust C reservation failures cause a nonzero exit status.

The table cases add 36 size actions, 1,675 copy actions, 683 table32 and 776 table64 initialization actions and 134 indirect calls, including two stack exhaustion checks. The bulk table scripts register five constant functions. The C linker accepts host callbacks, so the harness reads each original export once and binds its value through a callback. For a null table entry both native libraries report `indirect call type mismatch` where the spec expects `uninitialized element`. For an out-of-range indirect call they report `out of bounds table access` for `undefined element`. The harness uses `wtime-conformance encode` for the final array identity modules in `table_init.wast` and `table_init64.wast`. It checks that initializing two entries from one passive segment yields the same reference.

The C comparison replays 18 of 41 actions in `table_grow.wast` and loads the two modules that import tables without instantiating them. The 23 omitted actions need reference values, state created by those values or table imports. Neither C linker exposes these operations. The [reference fixture](../tests/fixtures/c-api/references.wat) adds 17 separate checks for indirect calls, host type errors and trap priority. Function references, external references and i64 share one machine representation and keep distinct Wasm type identities.

Use `--rust-store "$RUST"` after building the original Rust C API in debug mode. This compiles a [test client](../tests/fixtures/c-api/table_growth.rs.in) against that build’s unmodified Store library. It runs **41/41** growth actions with all eight modules from each compiler, including two table registrations and external reference payload checks. These results measure the generated modules on the Rust host. They overlap the 18 C actions. Omit the option for a C-only comparison.

To audit **module creation** for five locked table scripts, including that final GC module, use the following command. The audit checks the original file hashes and uses `wtime-conformance encode` for the array case. It returns a nonzero status if either library rejects a valid module.

```sh
python3 -B scripts/check_native_scalars.py --audit-tables --library build/libwtime_c_api.so \
  --library "$RUST/tools/wtime-c-api/target/debug/libwtime_c_api.so"
```

| Script | Rust v0.15.0 | Goose | Remaining native compiler gaps |
| --- | ---: | ---: | --- |
| `table_size` | 1/1 | 1/1 | |
| `bulk-memory/table_copy` | 52/52 | 52/52 | |
| `bulk-memory/table_init` | 41/41 | 41/41 | |
| `table_grow` | 8/8 | 8/8 | |
| `call_indirect` | 3/3 | 3/3 | |

The [array fixture](../tests/fixtures/c-api/arrays.wat) adds 16 checks for packed and wide elements, nested references, identity, nulls, bounds, allocation failure and recovery. The [native array emitter](../src/aot/store_arrays.goose) supports default, repeated, fixed and segment-backed constructors, length, reads, writes, filling, overlapping copies and initialization from data and element segments. Recursive type groups use the engine’s canonical type identities. The native host accepts isolated modules with array and struct globals and typed reference exports. The [struct emitter](../src/aot/store_gc.goose) uses the [Store ABI field widths](../src/aot/store_layout.goose) for alignment, packed loads and writes. The compiler calculates field offsets once per type, including inherited fields. The Goose host gives each such instance an 8 MiB heap within a single compressed reference window. On exhaustion, mapped functions request compaction before failing the allocation. Compiled callers expose [live reference maps](#native-gc-stack-maps-on-linux-x64) to a host with a moving collector. The [component linker](#running-trusted-native-component-bundles) gives all core instances in one component a shared heap. The [C snapshot API](#c-linking-and-embedding) supports a single managed heap. The [Goose prepared API](#restoring-a-prepared-native-instance) still excludes it.

Run the [native GC comparison](../scripts/check_native_arrays.py) to exercise arrays, structs and reference equality on both hosts.

```sh
python3 -B scripts/check_native_arrays.py --exchange --library build/libwtime_c_api.so \
  --library "$RUST/tools/wtime-c-api/target/debug/libwtime_c_api.so"
```

The seven locked `gc/array*.wast` scripts, `gc/struct.wast` and `gc/ref_eq.wast` contain 31 valid top-level modules and 312 invocations. Both compilers accept 31/31 valid modules. All four compiler and loader combinations pass the 211 array calls, 19 struct calls and 82 equality calls. Before native struct support at `2684ea7`, the Goose compiler accepted 24 modules and ran 211 calls. Of the 312 calls, 21 verify the C error for a managed reference result. The separate Store comparison below checks the returned reference kind. The interpreter checks the 28 invalid and one malformed WAT cases. The native comparison uses the Rust C interface’s trap text. That interface reports null array and struct dereferences as indirect call type mismatches and both array and element segment bounds errors as memory bounds errors.

Run the [native Store comparison](../scripts/check_native_casts.py) to check managed arguments and results on Linux x64. This requires the Rust checkout with its C library built, `goosew` on PATH and the previous `wtime-aot`.

```sh
python3 -B scripts/check_native_casts.py --rust-store "$RUST" --wtime-aot "$WTIME_AOT_BIN"
```

The [Goose test client](../tests/fixtures/c-api/casts.goose) passes host handles through the native call adapter. It reports reference kinds and host identities to the driver. Its extra exports are absent from the shipped C library. The [Rust test client](../tests/fixtures/c-api/table_growth.rs.in) uses the original Store and rooted references. Both clients load only the images generated locally during the comparison. They run the same 312 invocations as the C test, plus 168 from `ref_test`, `ref_cast`, `br_on_cast` and `br_on_cast_fail` and 17 from `extern`. All four combinations pass **497/497 actions in 42 modules**, including the 21 managed results that the public C API cannot return. The interpreter covers the 40 invalid and one malformed text cases in those 14 scripts. The native tests check the Store's `indirect call type mismatch` diagnostic for failed casts and null dereferences.

At `eefca7c` the Goose compiler rejected all ten modules in the four cast scripts. The [reference instructions](../src/aot/store_gc.goose) now use the instance's canonical type map. For a non-final type, the [host](../src/wasi/store_machine.goose) stores the first ten ancestors in each 64-byte type descriptor and a separate list for deeper hierarchies. As in Rust, the maximum depth is 1,024. The [generated programs](../scripts/check_precompiled.py) exercise a 12-level chain, reference identity after external conversion, loop parameters and overlapping block results. A Rust compiler can fold immutable globals into code, so the loader accepts its missing-slot marker for those globals.

The same command runs [the locked subtyping script](../scripts/check_native_subtypes.py). At `8d3ec0a`, Goose compiled 6 of 46 top-level modules. Both compilers now compile all 46 plus eight modules with incompatible imports. Each Store runs 29/29 calls, including 12 expected traps, accepts all seven valid import modules and rejects all eight incompatible ones with either producer. The interpreter checks the remaining 37 invalid WAT cases. The native comparison checks the rejection category, without requiring identical import diagnostics.

For indirect calls, the [function table check](../src/aot/store_tables.goose) uses the same canonical ancestor lookup as casts. A concrete function reference in a struct or array occupies a full machine word. The [Goose instance linker](../src/c_api/instances.goose) can bind a module containing only function declarations to a provider in the same Store. It interns both type graphs together, checks each named export against the requested type and installs the provider's function records in the new instance. This path does not yet execute imported calls across managed heaps. The test client provides access to this Goose operation without adding a public C entrypoint.

The same comparison reads the last two locked GC scripts, `i31.wast` and `binary-gc.wast`. At `1c49936`, the Goose compiler accepted five of seven i31 modules. It now compiles all seven, and both Stores pass **65/65 invocations** with these images. Rust at `2fe6f48` fails to compile the non-null table initializer on line 128 with `const global.get out of range`. Both Stores pass 62 calls with the remaining six Rust images. The driver reports the three blocked calls explicitly. Both compilers reject the malformed mutability byte at offset 14. Rust's C API adds a compilation prefix to the diagnostic.

Together, the 17 locked GC scripts exercise **591 invocations** on each Store with Goose images and **588** with Rust images. These numbers exclude invalid text modules and link assertions. Neither the action counts nor the fixed-size heap tests demonstrate moving collection.

The [global import fixture](../tests/fixtures/c-api/global-links.wast) checks scalar globals shared by several instances, including a write through a re-export, an immutable copy and two incompatible imports. Each consumer imports globals from one provider. Imported slots contain the address of the original cell, while defined slots hold values. Both interpreters pass all five assertions. Both native Stores return 23 with Goose images and 16 with Rust images. The [driver](../scripts/check_native_casts.py) reports the Rust divergence and checks a mixed run with only the module that copies the imported initializer compiled by Goose. Both Stores return 23 in that run. Managed globals and mixed import kinds remain outside this linking path.

The [Store call adapters](../src/aot/store_calls.goose) support up to 64 scalar parameters and 64 scalar results. Store ABI 5 has six integer argument registers, seven integer result registers and eight XMM registers per direction. Overflow values share one buffer per direction in declaration order. The Goose component fingerprint changed to v5-2 with the new register layout. Recompile older Goose bundles from source.

The [precompiled comparison](../scripts/check_precompiled.py) checks [floats](../tests/fixtures/precompiled/float.wat), [shared tables](../tests/fixtures/precompiled/shared.wat) and [18 mixed parameters and results](../tests/fixtures/precompiled/wide.wat). The component fixtures use the Rust wat crate’s parse_file output. The comparison runs each component with both compilers, then combines one fresh module from each compiler in a test bundle on the Goose host. Swapping the producers checks both call directions. A separate generated core program uses 20 arguments and results, including a zero-argument call that grows the operand stack. The [C callback](../tests/fixtures/c-api/callback.c) checks 18 values through an indirect call to the host.

### Native AOT differential matrix

The [replay script](../scripts/check_aot_matrix.py) uses a temporary copy of Rust v0.15.0. A [test hook](../tests/fixtures/aot/capture.rs.in) records the inputs and expected interpreter results before the Rust test runs its own native compiler configurations. The original C driver and Rust comparisons stay in place. Capture requires Linux x64, Cargo, a C compiler and a fresh output directory. The default comparison returns an error on any discrepancy.

```sh
python3 -B scripts/check_aot_matrix.py --reference "$RUST" --save build/aot-traces --aot "$RUST_AOT"
python3 -B scripts/check_aot_matrix.py --trace build/aot-traces --aot build/wtime-aot
```

All 54 original Rust tests in `x64::tests_oracle` passed. **52** use the shared comparison helper. They generated **62 sequences and 1,508 calls**. The other two test command-line integer parsing and Store allocation size. Separate Rust assertions on generated code, heap size overrides, incremental state and ISA-specific options are outside this replay. The driver checks result bits, arithmetic NaN rules, callback order and arguments, traps with untouched output buffers, exported globals and memory ranges. Each sequence runs on a new library instance. The call total below counts only complete passing sequences.

| Linux x64 producer | Sequences | Calls | Groups with all captured sequences passing |
| --- | ---: | ---: | ---: |
| Rust v0.15.0 | 62/62 | 1,508 | 52/52 |
| Goose `1592fd5` | 53/62 | 1,390 | 43/52 |
| Goose `10d2482` with native atomics and relaxed SIMD min/max | 55/62 | 1,405 | 45/52 |
| Goose with native GC | 62/62 | 1,508 | 52/52 |

The default x64 build and each of `--flag baseline`, `--flag opt-size`, `--flag guard-pages` and `--flag spectre-mitigations` passed the full replay. CI requires every sequence to match. Recapture older traces with `--reference` to include Rust's standalone GC guest, which checks its result against the interpreter. The x64 replay also runs 4,005 additional calls on one instance of the cyclic graph fixture. These exceed 256 MiB in cumulative allocations, grow the live set past 4 MiB, check allocation trap 12 with an untouched output buffer, then verify three more results on the same instance. Both producers passed these additional checks.

The [native x64 collector](../src/aot/native_gc.goose) uses two demand-paged spaces. The initial collection threshold is 4 MiB and the live heap limit is 256 MiB. The emitter reuses Store field layouts, constructor code and the validator's typed stack maps. It traces locals and operands, globals, tables, undropped element segments and exception payloads. A trap restores the suspended caller's root chain. The host must respect the reference representation and lifetime of the instance. Pure workers are unavailable on GC modules.

The CLI replay uses the production heap defaults. In a separate local build, setting `NATIVE_HEAP_INIT` to 4096 passed the matrix and standalone guest. Also setting `NATIVE_HEAP_MAX` to 8192 produced the expected trap 12 for `stress_growth(500)` between two successful `stress_ring(20)` calls. Initializers and modules that exceed the validator's stack map budget use checked allocation up to the hard limit without collection. The native exception arena retains all payloads for the life of the instance.

#### Native mitigation checks

Run `python3 -B scripts/check_aot_options.py --oracle "$RUST_AOT" --aot build/wtime-aot`
on Linux x64. With `--spectre-mitigations` set, the valid test module produced
22 accepted and 50 rejected commands on both Rust `6946bfe6` and Goose. Each
row covers direct and cached builds. The table lists accepted combinations.

| Backend | Output | Additional flags accepted in this comparison |
| --- | --- | --- |
| x64 | Executable and shared library | None, `--baseline` or `--pgo-gen PATH` |
| aarch64 | Executable and shared library | None or `--pgo-gen PATH` |
| c | Shared library only | None |
| rust | None | None |

Both compilers rejected `--guard-pages` and cached `--baseline --incremental`
in this matrix. The comparison checks status, diagnostics and the existence
of each requested output. Successful cache paths can differ. These checks
do not establish the behavior of generated instructions or tenant isolation.

Use the original Rust fixture builders and the C driver saved by the matrix above.
The [adapter](../scripts/check_native_mitigations.py) inspects the executable ELF
segment, compares results and traps for both flag settings, and reopens the same
four cache entries to check for unnecessary rebuilds.

```sh
python3 -B scripts/check_native_mitigations.py "$RUST" --backend x64 --oracle "$RUST_AOT" --trace build/aot-traces
python3 -B scripts/check_native_mitigations.py "$RUST" --backend aarch64 --oracle "$RUST_AOT" --trace build/aot-traces
```

For ARM64 emulation use the same cross compiler and QEMU options as the matrix
below. Against Rust `6946bfe6`, each producer matched all 24 calls per architecture.
The previous ARM64 emitter generated identical images for the two settings. Both
passed the call transcripts. The instruction checks distinguish the modes.
The extra Rust fixtures check the last valid four-byte access and three
boundary addresses, a dropped load that must trap, and two x64 selects
under register pressure. With mitigations off and on, Rust and Goose
each passed 38 library calls on x64 and 34 on ARM64. The x64 compiler
uses a carry-derived mask for ordinary private memory32 scalar accesses
with at least one standard page. The fallback keeps the fence. The
fixed-page images contain the expected SBB on x64 and CSDB on ARM64
only in the mitigated mode. The access and bulk fixtures also check
LFENCE on x64 and DSB NSH followed by ISB on ARM64.

The adapter requires `wat2wasm` and compares eight standalone executions
per producer per architecture, including exact trap text. Rust uses a
distinct Linux diagnostic for ARM64 memory32 guard faults. The Goose
emitter now selects the regular trap diagnostic for memory64 and for
mitigated memory32. Rebuild copied standalone images. The affected cache
keys changed. Both standalone launchers rely on process exit for address
space teardown. A library instead has to release a live instance.

Run `cargo test --locked --all-features --lib spectre` in the reference
`tools/wtime-aot` tree for the original internal checks. Rust passed 12
tests on Linux x64. These include producer-specific IR, fault injection
and incremental Store tests. The Goose image comparison checks observable
results and selected instructions. It cannot inspect Rust IR inside Goose,
measure speculative execution, or observe every byte before deallocation.
The ARM64 results here use QEMU. The ARM64 Store is tracked separately
in [#13](https://github.com/mewhhaha/wtime/issues/13).

#### ARM64 AOT differential matrix

The ARM64 CI job reuses the captured modules, inputs and C driver. It compares all driver output and compiler rejections directly with Rust ARM64. On x64, add `--qemu qemu-aarch64 --cc 'zig cc -target aarch64-linux-gnu'` and set `QEMU_LD_PREFIX` to an ARM64 sysroot.

```sh
python3 -B scripts/check_aot_matrix.py --trace build/aot-traces --backend aarch64 \
  --arm-oracle "$RUST_AOT" --aot build/wtime-aot
```

For the original ARM64 tests, run the following command on Linux x64.
Use a trusted checkout. Saved ARM64 traces include native shared libraries
which the driver loads when replaying with `--trace`.

```sh
QEMU_LD_PREFIX="$ARM_SYSROOT" python3 -B scripts/check_aot_matrix.py \
  --reference "$RUST" --backend aarch64 --arm-tests \
  --cc "zig cc -target aarch64-linux-gnu" --qemu "$QEMU_AARCH64"
```

All 60 ARM64 Rust tests passed. Of those, 23 exercised the shared
interpreter and simulator helper. Their 44 sequences supplied 407 calls
and 28 memory reads. The driver loaded each original Rust image and a
Goose image compiled from the same Wasm. All native transcripts matched
exactly under QEMU. In `a64_simd_236` and `a64_stage7_relaxed_simd_all20`,
both native producers differed from the simulator at 26 and four bytes
respectively. The differing bytes were quiet NaN signs and payloads.
The script reports the offsets and fails on other simulator differences.
The replay does not check the compiler's internal assertions about
instruction selection, allocation, or reuse.

In the separate x64-derived matrix under QEMU, both producers ran 52 sequences (1,100 calls). Both rejected nine GC modules and one threading module for the library target (408 calls unexecuted). The rejection messages and all executed results matched with defaults, `--flag opt-size` and `--flag spectre-mitigations`. Rust accepts `--baseline` only on x64.

With `--flag guard-pages`, 51 sequences (1,097 calls) and ten admission errors matched. In `vector_stack`, both returned trap 2 for a 16-byte store starting at 65,521 in a 65,536-byte memory. Rust ARM64 under QEMU changed part of the final 16 bytes. Goose checks the whole range first and preserved those bytes, matching the interpreter. The comparison reports this difference and exits unsuccessfully.

Omitting `--arm-oracle` compares directly with the x64 interpreter traces. Goose improved from 35/62 to 50/62 after adding scalar operations, conversions and [AdvSIMD instructions](../src/aot/a64_simd.goose). Both ARM64 producers differ from the x64 interpreter on the same ten admission errors and two SIMD memory checks. The latter differ in NaN sign or payload in `hill1_simd_236` and `stage7_relaxed_simd_all20`. Both ARM64 producers returned identical bytes in those two sequences.

### Native tables, memory and exceptions

Run the [native comparison](../scripts/check_native_tables.py) against the original v0.15.0 source and its debug AOT compiler. Set the backend to `aarch64` on ARM64. For cross testing on x64, add `--qemu qemu-aarch64 --cc 'zig cc -target aarch64-linux-gnu'` and set `QEMU_LD_PREFIX` to an ARM64 sysroot.

```sh
python3 -B scripts/check_native_tables.py "$RUST" --backend x64 --oracle "$RUST_AOT"
```

The script compiles five unmodified builders from the Rust AOT crate’s `src/x64/tests_oracle/fixtures.rs`. The [C caller](../tests/fixtures/aot/tables.c) repeats each sequence on two fresh instances. It compares returned bits, trap codes, primary memory length and the original memory ranges after calls, including traps. The [standalone guest](../tests/fixtures/aot/tables.wat) also checks vector global initialization, lane replacement and preservation of an adjacent scalar global. Before this change only wide arithmetic ran on Goose x64, and none of these modules compiled on Goose ARM64.

| Original fixture | Calls per instance | Coverage |
| --- | ---: | --- |
| Bulk operations | 11 | Passive data, element drops, memory and table copy, fill, growth and traps |
| Table64 and function references | 17 | Large indices, typed calls, null references and 100,000 indirect tail calls |
| Multiple memories | 7 | Three memories, active segments, SIMD lanes, growth and cross-memory traps |
| Exception handling | 14 | Mixed scalar and vector payloads, nested catches, rethrows, tail calls and ordinary traps |
| Wide arithmetic | 32 | Carry, borrow and signed and unsigned products on eight inputs |

Both backends match all 81 calls by default and with each of `--guard-pages`, `--spectre-mitigations` and `--opt-size`. x64 also matches with `--baseline`. A separate [standalone program](../tests/fixtures/aot/tables.wat) checks successful growth, initialization and copies across memory32 and memory64, then calls through a grown table. These comparisons test observable execution. They do not measure instruction selection or verify mitigation coverage.

[Native exception references](../src/aot/native_exceptions.goose) use offsets into a per-instance 4 MiB arena. Workers copy the occupied prefix so saved references retain their meaning. The managed Store continues to use its own allocator. The native tests cover locally defined tags and tables. Imported tags and tables, native GC and broader reference operations remain open for standalone artifacts.

### Native executable and library profiles

Use `--backend x64` or `--backend aarch64` with `--pgo-gen PATH`. Executables write a WTPGO2 profile on normal return. Library Protocol instances write it on `wtime_aot_drop`. A profile records function entries, up to three candidate functions per indirect site, and counts for both outcomes of conditional branches. Each instance has its own counters. Dropping another instance with the same path replaces the file.

Use `--pgo-use PATH` to consume WTPGO1 or WTPGO2. The compiler checks the file format before reading the module and then verifies the module digest, function count and indirect site count. It places frequently called functions first while keeping site IDs in module order. After at least 64 calls, both native backends rank up to three distinct targets with at least 16 hits and 15% of calls each. A combined share of 75% qualifies the group for direct calls. Otherwise a single target with at least 60% can qualify. Direct calls require a matching signature and use the checked dispatcher for misses. On x64 the legacy `--baseline` flag limits specialization to functions with hot entry or edge counts. The cache key includes the generation path and the supplied profile bytes.

Run [the profile comparison](../scripts/check_aot_profiles.py) on the matching Linux host with `python3 -B scripts/check_aot_profiles.py --backend x64 --oracle /path/to/rust/wtime-aot`. Use `--backend aarch64` on ARM64. For cross testing, also set `QEMU_LD_PREFIX` to a guest sysroot and supply `--qemu` and `--cc` for the guest runner and C compiler. Without a local `wtime-conformance` the script uses `wat2wasm`.

Per backend, the comparison checks these cases against Rust `6946bfe6`.

- Four single-leaf and multi-leaf training profiles and 56 cross-compiler runs cover alternate targets and traps.
- Retraining changes executable code in 32 combinations. Another 84 calls check ranked targets, invalid indices and fallback traps.
- Eight cached branch profiles cover both directions of `if` and `br_if`. Each compiler runs the opposite path for each profile and checks reuse of byte-identical profiles across producers.
- Four library profiles and eight cross-compiler runs cover two indirect sites with different target distributions and four- and 200-iteration loops.
- 84 comparisons check status, stdout and stderr for malformed, incompatible, oversized, missing and nonregular profiles. Both compilers also accept the legacy site layout.

The compared profiles match byte for byte. More complex control flow can produce different block IDs and edge sets because Rust assigns counters after its SSA transformations. Goose expands only a subset of short counted loops and uses edge counts at function granularity. Polymorphic inlining and simultaneous worker updates remain open. Both native backends reject `--train`. That option belongs to the [Rust source backend](#rust-source-backend-on-linux). Standalone x64 still requires locally defined tables.

### Standalone process I/O

On Linux x64 the compiler embeds [process.goose](../src/aot/support/process.goose) for standalone programs with supported Goose OS imports. The [native bindings](../src/aot/x64_process.goose) use a private page of stack memory for fixed arrays and temporary mappings for file contents and listings. The guest supplies its own `goose.reserve` callback. The host checks guest ranges after the callback because memory may have grown.

File and environment access are denied by default. Each `--allow-files DIR` pins a directory descriptor (up to 32). Opening descendants requires Linux openat2 with RESOLVE_BENEATH and descriptor paths from /proc/self/fd. Directory listings sort raw byte names, skipping names with line feeds. Each `--allow-env NAME` grants a key (up to 64), with `*` granting all keys. Pass guest arguments after `--`. These imports apply to standalone x64 executables. Shared library hosts and WASI descriptors have separate implementations.

Run `python3 -B scripts/check_aot_process.py --oracle /path/to/rust/wtime-aot`. It checks both compilers against the expected bytes for 15 combinations of file size, grants and byte limits, including guest memory growth and a directory with 606 entries.

### Standalone numeric I/O

The direct interpreter and AOT hosts share the [exact decimal formatter](../src/types/decimal.goose). The build script compiles [numbers.goose](../src/aot/support/numbers.goose) to Wasm with goosew and stages it beside the compiler entrypoint for `embed_file`. Use `scripts/build.py` for both type checking and building the AOT entrypoint. The x64 compiler links the library into programs that import float formatting, raw digits or benchmark input. The generated ELF needs no sidecar library. Each call uses a private page of stack memory for fixed-size arithmetic and a separate output buffer. This increases the stack requirement and artifact size for programs with numeric imports. The native backend checks the declared guest slices before copying results.

Run `python3 -B scripts/check_aot_numbers.py --oracle /path/to/rust/wtime-aot`. Both compilers receive the same Wasm. Their native executables read signed decimal bit patterns at runtime and print the reinterpreted floats. The comparison covers 4,132 values per width, decimal input, EOF and malformed integer input.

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

To compare both libraries with Rust `6946bfe6`, prepare the three guest inputs
with WABT and run the client check on the target. On Windows use Python 3
and Clang with the MSVC SDK. Set `RUST` to the Rust checkout and `TOOLS` to
the directory containing the finished libraries.

```sh
mkdir -p clients
for guest in core command callback; do
  wat2wasm "tests/fixtures/c-api/$guest.wat" -o "clients/$guest.wasm"
done
cargo +1.99.0 build --locked --manifest-path "$RUST/tools/wtime-c-api/Cargo.toml"
python3 -B scripts/check_c_embedding.py "$RUST" "$TOOLS" clients
```

The check uses sections 0, 1, 1c and 6 of the original C client. It exchanges
modules and snapshots in all nine producer/reader combinations and compares
fuel. Five additional clients cover lifecycle, reentrant callbacks, epoch
interruption, stale handles and Preview 1 commands. This check excludes
components and HTTP.

The Linux ELF shared library writer emits section headers for the link editor as well as program headers for the dynamic loader. The section table adds 712 bytes to a library with read-only data and leaves the load segments unchanged. The end-to-end suite uses `cc` to link a C99 program to a generated x64 library and checks arithmetic, persistent globals, memory and data initialization in a fresh process. Its ten-argument call exercises all six System V integer argument registers and four stack arguments during lazy initialization and on a second invocation. Floating-point parameters use a separate calling convention and are outside this check. Cached x64 and AArch64 shared libraries use a new cache revision. The ten-argument direct call is specific to x64.

On Linux x64, [build.py](../scripts/build.py) compiles [the library](../src/c_api_linux.goose) and a temporary [embedding linker](../src/c_api_link.goose) with Goose. The previous wtime-aot bootstraps the linker. Only this build tool resolves the internal native pointer operations. The public wtime-aot compiler has no such resolver. The resulting shared library serializes calls into the Goose runtime. Engine epoch increments run independently so a second thread can interrupt guest execution. Calls on unrelated Stores also serialize. The private embedding host reserves 256 GiB of sparse virtual address space for its memory64 heap and a separate range for each guest memory. This also applies to independent listener contexts. Linux commits pages as used. A process with a low address-space limit may be unable to load the library. Each goosew allocation region needs room for its largest object, including the native component frame buffer. With 16 GiB the four-table command ran out of region space. At 64 GiB a command with many instances still exhausted the region. The public x64 compiler retains its 16 GiB cap.

On Linux x64, `libwtime_c_api.so` exports exactly the 77 functions in [wtime.h](../include/wtime.h), including the three-argument `wtime_instance_new`. Clients using the 12 scalar compatibility symbols, including `wtime_scalar_instance_new` and the ABI markers, must now link or load `libwtime_scalar.so` from the same build. The standalone scalar Wasm target retains its one-argument `wtime_instance_new`. The regular suite links the [lifecycle](../tests/fixtures/c-api/lifecycle.c), [core](../tests/fixtures/c-api/core.c), [snapshot](../tests/fixtures/c-api/snapshot.c) and [callback](../tests/fixtures/c-api/callback.c) C99 clients and also exercises the scalar interface. It checks memory and table isolation between Stores, indirect calls after table growth, handle lifetimes, error ownership, typed and mixed scalar calls, epoch interruption from another thread and recovery.

Run the following from the repository root with `RUST` pointing to an unpacked Rust checkout at `2fe6f48`.

```sh
python3 -B scripts/check_c_api.py "$RUST" --library build/libwtime_c_api.so --core
python3 -B scripts/check_c_api.py "$RUST" --library build/libwtime_c_api.so --wtime-aot "$WTIME_AOT_BIN"
```

The full comparison compiles layout probes with C11 and Rust. They agree on the four scalar tags and on the sizes, alignments and eleven field offsets of the value union, value, byte buffer and WASI result. The public header stays C99 compatible. The [generation client](../tests/fixtures/c-api/generations.c) calls typed and generic exports and both memory operations with a different Store and then with a replacement Store. Each combination of pooling, fuel and epoch interruption checks eight returned errors plus growth, contents and a valid call on the new instance. The comparison checks the error text returned through the C ABI, including both generations. Rust's panic hook also prints source locations to stderr.

A Store receives a generation on creation. A live instance wrapper keeps the generation even after the Store releases its slots. The library checks it before following a slot pointer, including for private provider links. Deleting a wrapper still leaves its slot and host references alive until Store deletion. The [callback client](../tests/fixtures/c-api/callback.c) releases the linker before either Store, exercises a rejected duplicate, a trap, a bad result tag and successful calls, then checks that the finalizer ran exactly once.

The first command extracts sections 0 through 1c and 6 of the Rust C99 integration client. It adds diagnostics and file exchange, retaining the assertions for mixed arithmetic, memory, traps, fuel and compiler-disabled engines. Both implementations pass on raw Wasm and on the two native module images, including the same remaining fuel of 9,941. Only load trusted native images. The second command compares the original public header, all 77 public function names and both integration tests from `c_smoke.rs`. Both Linux x64 libraries pass. The original C99 client calls 71 functions. The separate live HTTP test imports a declarations-only Rust crate so that it calls the selected shared library. The harness verifies a dynamic reference to `wtime_http_server_start` before running the test.

The same command runs four tests from the Rust library through the public ABI. The 25 private configuration assertions run separately on the original Rust library and a test build of Goose. The [Goose accessor](../tests/fixtures/c-api/config.goose) reads stream modes, buffered input, fuel, epoch deadline and network policy. A [test adapter](../tests/fixtures/c-api/config.rs.in) translates those values to the original test's types. All 25 matched. The comparison also checks that neither accessor is exported by the shipping library. For the double-delete test, a WASI command supplies the same five output bytes from the library's own allocator. The tests cover invalid lengths, null handles, initialized output, callback finalizers and HTTP errors.

The [C comparison](../scripts/check_c_api.py) also replays 18 Preview 2 commands. It compares the error message, exit code and both output buffers before freeing each result through its originating library. Five errors previously lacked the Link or CanonicalAbi prefix, including two that also contained a CLI backtrace. All 18 results now match. Four additional commands exercise the native component frame layout.

Pass `--poll` to the second command with the Rust `wasm32-wasip2` target installed. Five guests create an absolute timer subscription and then drop it, call `ready`, block, poll or supply an empty list. The comparison runs each guest twice with a five-memory limit. In the second run, a live Store holds four memories and the command itself uses the fifth. Dropping the subscription still succeeds, and an empty list still fails validation. The three valid polling operations require an additional memory for the Preview 1 bridge. Both libraries reject those operations at capacity. The comparison improved from seven to ten matching cases.

The [command client](../tests/fixtures/c-api/command.c) exercises argument, environment and preopen ownership, binary stdin, independent output streams and an unconfigured fuel budget. The [HTTP client](../tests/fixtures/c-api/http.c) makes requests after releasing the original engine, component and configuration. It checks a duplicate bind, invalid budget combinations, interruption of a looping handler, a successful follow-up request and repeated shutdown. The test driver also verifies that the blocking entrypoint returns after SIGTERM in a single-threaded program.

The nonblocking listener runs on a separate Linux thread with its own Goose memory and machine stack. HTTP workers use separate processes and Linux clone-specific waits so that their exits do not send SIGCHLD to the embedder. Native handlers watch the control channel and request deadline from a thread in the request process. That process exits after one request. The blocking entrypoint masks SIGINT and SIGTERM on its calling thread while serving. Other threads in a multithreaded embedder must arrange their own signal masks.

[Snapshot support](../src/c_api/snapshot.goose) uses WTSN0001 version 3 and the native module fingerprint. With the same compiled math image, Rust and Goose produce identical 8,181-byte snapshots and restore each other's snapshot. A separate two-instance test covers ordered globals, sparse memory pages, growth, repeated restore, checksum rejection and mismatched instance counts. Snapshots require the matching compiled module. Compiling the same Wasm independently in Rust and Goose yields different native fingerprints. The wire can include one [continuation arena](#compiling-stack-switching-on-linux-x64) with unstarted or consumed handles. [Table snapshots](../src/c_api/table_snapshot.goose) support local functions and continuations. [Managed snapshots](../src/c_api/heap_snapshot.goose) support one instance with a nonempty heap up to the native 8 MiB limit. Capture stages a compact copy and normalizes compressed references. Restore checks object boundaries, canonical types, the first object on each 512-byte card and root relocations before publishing the replacement. The [cyclic graph](../tests/fixtures/c-api/snapshot-graph.wat) checks 520 aliases across two tables, mutation through a cycle, a tagged i31, empty restore and rejection of an inconsistent card index without changing the existing graph. Imported Wasm resources and suspended stacks are outside this subset.

The [snapshot comparison](../scripts/check_native_snapshots.py) extracts the heap provider from the [GC component](../tests/fixtures/precompiled/gc.wat) and adds an export to clear the final table entry. A local handle restores a live passive segment after `elem.drop`. Both libraries reject a serialized snapshot containing a live passive segment with `StoreSnapshot cannot verify serialized passive GC element types`. The V3 metadata records the ranges without their original reference types. After the segment is dropped, the libraries can exchange bytes and recover the table value. Clearing the last table reference then reduces the compacted heap from 24 bytes to zero.

The [multi-memory guest](../tests/fixtures/c-api/snapshot-memories.wat) has private, shared and private memories in declaration order. The comparison also runs an all-private variant. Both C libraries exchange the original 4,097-byte snapshot and the 16,409-byte snapshot after growth and writes. The wire orders private memories before shared ones. Restoring a smaller private memory clears the entire visible region before applying sparse pages and leaves the grown pages accessible. Both hosts reject shrinking shared memory before changing any destination bytes. The Goose library serializes Store access and owns the mappings. This comparison does not cover simultaneous guest writes during capture.

[Function relocation](../src/c_api/function_snapshot.goose) supports local definitions and scalar host callbacks inside heap fields, globals, tables, continuation entries and bound arguments. A Store using callbacks must have one instance. The two adapted guests from Rust’s `store_suite.rs` drop the extra host EqRef result at the C boundary. The guest global retains the object graph. The original host weak references, ephemerons and explicit roots remain specific to Rust’s host. Both libraries produced 8,325 bytes for the closure guest and 8,297 bytes for the portable guest with either compiler’s images. Registering unrelated types in Rust shifted the leading heap type ID from 1 to 5. Both destinations resolved their own callbacks with biases of 1,000 and 2,000. The [continuation guest](../tests/fixtures/c-api/continuation-callback.wat) uses a callback as both the initial function and a bound argument, which gives 2,007 and 4,007 after restore.

The [linker](../src/c_api/linker.goose) supports scalar function imports. A callback can return an owned error, including one created by reentering the library on the same thread. Each Store retains its bindings until deletion. A single finalizer runs after the linker and last Store release the definition. Calls on another thread wait for the current call to finish.

With `wtime_config_pooling` enabled, the engine limits active Stores, core instances, memories and tables separately. A module may declare at most four memories and four tables, counting imports. Instantiation charges only definitions against the shared Engine limits. A zero limit selects 1,000. The first core instantiation reserves a Store slot. An import mismatch releases the core instance slot. A trap after publication retains the instance and any host bindings until the Store is deleted. Deleting the C instance handle alone leaves the Store intact. The engine can keep up to 100 unused linear memory reservations, subject to the configured capacity. It zeros up to 256 KiB of resident memory and discards the remaining pages before reuse. Engine deletion releases all reservations.

The [C pool test](../tests/fixtures/c-api/pool.c) checks limits of one through four, start traps, missing imports, reuse across five Store lifetimes and contention with WASI commands. It checks per-module limits on compilation and deserialization, and verifies that deleting a Store releases its memory and table slots. Preview 2 and 3 commands check the aggregate linked plan against live C Store allocations before instantiation. Error ordering can differ from sequential admission when several limits are exceeded at once. Preview 2 stdio writes and polling also require a free memory slot when Rust would lazily allocate the Preview 1 bridge. Coverage of this bridge accounting is incomplete for other host calls.

The [shared pool](../src/wasi/pool.goose) uses four Linux eventfd semaphores per pooled C Engine. Stores, WASI commands and listener workers reserve from the same counters. A failed reservation returns any partial claims. The Engine retains the descriptors until the last handle, including any listeners, is deleted. The [HTTP client](../tests/fixtures/c-api/http.c) holds a streaming request open while checking a second listener, a Store and both command APIs, then checks reuse after shutdown. Workers explicitly shut down the write side of their control socket after the last packet. This lets a listener join its workers even when another listener forked while both ends of a socket pair were open. The C adapter repeats the shared pool test 16 times on each host. The standalone runner creates the same counters for each pooled listener. HTTP/1.1 and HTTP/2 handlers request one extra memory on first use of the Preview 1 bridge. Their parent reserves it and releases it on completion or cancellation.

The [continuation pool](../src/wasi/store_cont.goose) honors the C Engine’s stack count and configured continuation stack size. Linux discards private pages before retaining up to 100 idle stacks per Engine, bounded by the stack limit. The native component linker can share a [pool](#native-pool-limits-and-epochs) across Stores on one thread. Warm table pooling and cross-worker async accounting remain open.

The Linux x64 C host supports up to 65 private memories per core instance with one-byte or 64 KiB pages. Memory exports use their own descriptors for reads, writes and growth. Imported memories remain unsupported in this host. The C WASI Preview 1 and component Preview 2 and 3 commands use the native Store path. The HTTP server accepts Preview 2 and 3 handlers. The native command and component hosts also support multiple memories. Core instances in a component can import memories from other instances. They support synchronous [stack switching](#compiling-stack-switching-on-linux-x64) and a subset of tables and GC. The library accepts trusted precompiled components with the pinned Rust or Goose build identity. The Rust host rejects Goose's distinct component fingerprint. The [native cache](#native-store-cache-on-linux-x64) is shared by engines with compatible configurations. The C continuation stack size defaults to the smaller of the configured async stack size and 2 MiB, with a 64 KiB minimum. Input buffers for compilation and deserialization are limited to 256 MiB.

## Component binary format

[Decoding](../src/component/binary.goose) and [static validation](../src/component/validation.goose) are separate operations. Use `wcomp::decode_and_validate` before using component declarations. The decoder owns the binary, records byte spans and stores nested components and type declarations in preorder. Follow `next` to skip a subtree. The validator keeps separate index spaces per scope and carries type information through imports, instances, aliases and re-exports. It checks aggregate types, resource origins, transitive borrows, core signatures, canonical options, memory widths and async payloads. The [encoder](../src/component/encode.goose) writes the decoded declarations and preserves custom data and embedded core module bytes.

The [component replay](../scripts/check_component.py) records all 84 decoder calls from 32 Rust tests at `2fe6f48`, covering 71 different inputs. It also validates and re-encodes each successful decode independently. Run `python3 -B scripts/check_component.py --capture` to regenerate the compressed fixture in a temporary Rust checkout. The normal `scripts/test.py` run builds the [Goose harness](../src/test_component.goose) and replays the fixture without Rust.

| Component result | Matching calls |
| --- | ---: |
| Decode errors including category, message and offset | 13/13 |
| Static validation errors including message | 19/19 |
| Successful validation and outer section count | 52/52 |
| Byte-for-byte encodings after successful decode | 71/71 |

Before static validation, all 19 invalid cases passed the Goose checker. The end-to-end suite checks `wtime-component check` and `wtime-component inspect` on WIT, core modules and components with multiple declarations per section. These results cover the binary format and exclude linking, component execution, composition and WASI Preview 2 or 3 behavior.

For a wider comparison, run `python3 -B scripts/check_component.py --host` with `GOOSEW` and `WTIME_AOT_BIN` set. This builds the TLS-enabled Rust component host in a temporary checkout and requires its native and WASI Preview 2 tests. The Linux x64 run used Rust 1.99 with the `wasm32-wasip2` and `wasm32-unknown-unknown` targets. Set `TMPDIR` to a directory with room for the Cargo build. Rust ran 202 tests and ignored the opt-in HTTP throughput benchmark. Goose matched 222 decoder and validator results from 150 distinct binaries, including a 2.95 MB WASI program, and all 221 re-encodings. The script discards these binaries after comparison. Rust still executes the host workloads.

## Component resources

The [resource table](../src/component/resource.goose) assigns nominal type IDs and tracks owners, borrows and outstanding loans. A transfer changes the handle while preserving the representation and payload. The caller can roll back a transfer on a failed operation. Use `with_borrow_scope` and `scoped_borrow` to release both direct loans and table entries on return, including error returns.

The embedding owns host payload storage and supplies a type tag and 64-bit key. After `drop_handle` removes an entry, pass its pending destructor to `invoke_dtor`. A host callback can then allocate or drop another handle. A guest destructor receives the representation as an i32 in the same Store. The [resource tests](../src/test_resources.goose) cover these paths in isolation, including execution of a [Wasm destructor](../tests/fixtures/component/destructor.wat).

## Component execution

The [linker](../src/component/linker.goose) stores host definitions and typed function signatures. Register top-level functions and resources in group zero. Use `linker_instance` for named interfaces. Each [instantiation](../src/component/instance.goose) needs a fresh `ComponentInstance` with its own empty `ComponentLinker` for bindings and `ResourceTable`. Instantiation copies the definitions, validates the bytes and resolves declarations in order. Only explicitly passed arguments are visible to nested instances. The top-level linker and exported interface lookups prefer exact names and then the highest compatible version of the requested kind.

For repeated instantiation, create a `ComponentPre` with a dedicated empty `Component` and `ComponentLinker` as backing storage. Call `prepare_component` once with an initialized Engine and the host definitions. This compiles every embedded core module and checks component imports without running guest code. The plan retains a copy of the linker. The same operations are available separately as `compile_component` and `prelink_component` if you need to inspect exports between them. Keep both backing objects alive and unchanged. Call `instantiate_prepared` with the same Engine, a Store and a fresh instance. Core addresses, canonical adapters and start functions are resolved at instantiation. The plan does not pool live instances.

Use `call_interface` with an empty interface name for top-level functions. The caller supplies a callback for both instantiation and invocation. It receives the registered callback ID, any pending destructor, the arguments and an output slot. The [canonical adapters](../src/component/canonical.goose) cross core Store boundaries using reentrant guest calls, support scalar and resource arguments, and restore temporary loans on return. They also invoke guest or host destructors after removing the handle. The separate table helper `invoke_dtor` uses a core call without imports.

The [execution tests](../src/test_instance.goose) run 18 scenarios using 16 binaries captured from Rust component and component-host tests, including the three-stage chain and diamond composition outputs. The chain actually calls through all three nested components. The tests exercise missing and mismatched imports, start calls, SemVer, explicit nested arguments, guest and host destructors and borrow lifetimes. The tests compare prepared and direct link diagnostics. Each successful plan creates instances in two different Stores without growing the compiled module list. Start callbacks must run once in each Store. The [composition client](../src/test_composer.goose) also rebuilds both wrappers from seven original children. The 728-byte chain and 519-byte diamond must match Rust byte for byte and return 42 and 53 respectively.

The [shared context API](../src/component/context.goose) links components compiled separately. Call `begin_context` on a fresh instance, then `instantiate_with_context` for each member. Use `define_instance_from` between members to import an earlier export by zero-based provider number. Each member starts with its own copy of the root host imports. The context keeps one resource table, so loans and guest destructor calls refer to the original provider. The most recent member supplies the default exports. A live context cannot be copied into a reusable plan or instantiated in another Store.

For trusted Linux x64 bundles, first build a `ContextImages` reservation. Use Store ID zero on a scratch instance and replay the same links with `plan_context_member`. Call `reserve_context` on the live instance before instantiating the first member. This keeps native frame addresses stable through guest starts. Interpreter contexts need no reservation. Use one execution mode throughout a context. Discard the context after a partially executed start fails.

Run `python3 -B scripts/check_precompiled.py "$RUST" --bin-dir build --goosew "$GOOSEW" --wtime-aot "$WTIME_AOT_BIN"` against Rust `6946bfe6`. The [adapter](../scripts/check_component_chains.py) runs the original Rust resource and suspension tests, captures the inputs and exercises the interpreter and both native producers. The [counter client](../src/test_resource_chain.goose) checks both a composed wrapper and separate provider and consumer. Adding five and seven to ten and dropping the counter once must yield 2201 with an empty handle table. It also checks missing and duplicate definitions, wrong Store, wrong native image order and the Store-bound prelink diagnostic. See the Preview 3 checks below for async execution coverage.

`wtime-run file.wasm` accepts Preview 1 core modules and Preview 2 commands. The [Preview 2 adapter](../src/wasi/preview2.goose) invokes `wasi:cli/run`, shares the output stream resource across stdout, stderr and the streams interface, and unwinds on explicit exit. The [indirect adapter](../src/component/indirect.goose) checks guest pointers and alignment. The host can read a lifted byte list with `byte_contents` during the callback. That storage belongs to the instance and expires on return. The same call-scoped storage holds nested result fields. Indirect results support scalar payloads, lists, records, tuples, tagged cases and strings. The adapter calls the guest's `cabi_realloc` for nonempty buffers, checks the resulting alignment and bounds, and writes the pointer and length. The [list adapter](../src/component/canonical.goose) uses the element's aligned memory layout to lift nested records, tuples, lists, tagged payloads, strings and handles. The outgoing UDP packet list exercises a byte list and an optional socket address inside each record.

### Synchronous canonical calls

Use `get_typed_func` to check a parameter list and result type against an export before calling `invoke_component`. Supply the instance's type IDs for structured values. An export that needs more than 16 flat arguments receives a pointer to an aligned tuple in guest memory. A guest calling an imported function uses the same layout for its spilled arguments. For results wider than one core value, a lifted guest returns a pointer and a lowered import receives a trailing output pointer. The adapter copies the result before calling the guest's post-return function. Both post-return and allocation prevent calls back into host imports.

[Canonical strings](../src/component/strings.goose) use UTF-8 in the embedding. The guest can select UTF-8, UTF-16 or compact Latin-1 with UTF-16 fallback. The high length bit in compact strings selects UTF-16, which always requires two-byte alignment. Rust’s interpreter uses byte alignment for compact Latin-1, while the native host requires two-byte alignment. Goose follows the corresponding host when allocating and reading the payload. The `compact` guest reports the alignment supplied to its allocator. The tests also check reads from odd and even addresses.

[The call tests](../src/test_canonical_calls.goose) replay 13 [component binaries](../tests/fixtures/component) captured from the Rust v0.15.0 host at `2fe6f48`. Run them through `python3 -B scripts/test.py`.

| Fixtures | Upstream test source | What the Goose checks cover |
| --- | --- | --- |
| `spilled`, `strings`, `compact`, `primitive` | `native_component.rs` | Twenty arguments forwarded to a host function, record results with both result cases, two Stores, string bytes and length tags, alignment, NaN and scalar conversions |
| `bad-lift`, `bad-alloc`, `bad-lower`, `bad-post` | `native_component.rs` | The embedding rejects incorrect target, allocator and post-return signatures during instantiation |
| `rollback-lift`, `rollback-lower` | `native_component.rs` | An oversized string following an owned resource restores the original handle in both directions |
| `nested` | `v070_ecosystem_e2e.rs` | A 17-slot record with nested lists, flags, variants, optional metadata and strings, including allocation and post-return counters |
| `leave` | `remediation_regressions.rs` | Rejected callbacks during allocation and post-return, then successful calls after both traps |
| `typed` | `wasi_http_sockets_async.rs` | Exact type lookup and mismatches, interface calls, string and byte arguments, option, result and tuple values |

The same Goose client checks all 13 fixtures in the interpreter and on Linux x64 with native bundles from each compiler. Run `python3 -B scripts/test.py` for raw inputs and Goose bundles. Run `python3 -B scripts/check_precompiled.py "$RUST" --bin-dir build --wtime-aot "$WTIME_AOT_BIN"` for Rust bundles. The four negative cases require validation failures. The nine positive cases require a loaded native module when using a bundle. For the two forbidden callbacks in `leave`, the native error must name the failing frame (`cabi_realloc` or `post_ret`) and preserve the interpreter diagnostic. The native offsets differ between producers. A subsequent call must succeed after each trap.

The [aggregate client](../src/test_aggregate.goose) sends a one-field tuple of `f64`, a one-field record of `u64` and six flags values through a guest that forwards each call to a host import. A single-slot result keeps the core type of the enclosed value. For flags with at most 32 labels, use `ComponentVal.bits`. For larger sets, `first` and `length` select `U32` entries in `inst.children`, starting with the low word. Missing words become zero. Extra words and unused high bits are ignored. Counts of 5, 32, 64, 65, 512 and 513 exercise padding, full words and the transition from sixteen flat arguments to a pointer. The [Rust client](../tests/fixtures/component/aggregate.rs.in) checks the same [generated guests](../scripts/canonical_inputs.py) with the interpreter and native host.

Three more calls cover an `error-context` directly, inside a tuple and twice in the same pair. Import [component.objects](../src/component/objects.goose) to create and drop contexts in `HOST_CONTEXT_SCOPE`. A `ComponentVal` with type `ERROR_CONTEXT` holds the handle in `bits`. Each crossing allocates an independent handle in the receiving scope. The handles share the immutable debug message until the last one is dropped. The tests compare the returned handle IDs and message with both Rust hosts and check that a stale second argument rolls back the first clone without releasing the original.

The same clients forward a `future<u32>` and a `stream<u32>` through a host callback. Each instance has its own sequence of async handles. [Channel creation and lookup](../src/component/channels.goose) default to `HOST_CONTEXT_SCOPE` for host callers. Pass an explicit component scope to work with guest handles. The host starts with reader 1 and writer 2. The callback receives reader 3 and the caller receives reader 4. Each move invalidates the previous reader and preserves the writer, including when both available handle slots are in use.

[Reader transfers](../src/component/transfers.goose) reject a mismatched element type, a pending read or a reader joined to a waitable set. A queued notification follows the reader and returns with it on rollback. The client also replays the two-instance future case from Rust’s `component_async.rs`. Both instances allocate ID 1. Only the destination can read the value 555 from the original writer after the transfer. The echo guests use scalar channel elements.

The [future and stream payload tests](../scripts/canonical_inputs.py) send a pair of integers, a string, a byte list and an optional string. Each guest overwrites the source memory after writing. Half the guests read immediately. The others start the read before the write, then poll a waitable set. Only the original read supplies a guest allocator. Each guest runs twice and checks the original value. The Goose client also checks that the queues and temporary storage are empty after each call.

[Queued futures](../src/component/future_values.goose) keep scalars inline. They copy nested values and byte ranges into storage that survives a return from the writer. Moving a queued value between futures preserves its offsets. The host checks cancel the first of two strings, forward the second and recover it after reusing the original buffer. Guest calls use the allocator and string encoding from the read, including when delivery finishes during a poll. [Low-level Store reads](../src/component/waitables.goose) without a guest allocator support fixed layouts. Guest-to-guest streams also retain aggregate values in these arenas. A failed lift rolls back the full batch. A delayed read uses its original allocator for just the prefix announced in its event. The [aggregate client](../src/test_aggregate.goose) checks cancellation, interleaved streams, a future that survives compaction and an invalid second string. The client also checks nested owned resources, readable endpoints and cloned error contexts. A failed transfer unwinds earlier fields. A blocked write retains its moves until acceptance or cancellation. Closing a reader releases unread values, including values held by a nested future. Borrowed handles cannot be queued.

The [precompiled comparison](../scripts/check_precompiled.py) also runs four selected tests from Rust’s `component_model.rs`. It captures the guest allocator, the first 2,048 bytes of guest memory and all 30 typed slots for a 20-field record after 12 string round trips. Goose uses that allocator and compares memory and slots exactly. The client also checks the error category for 15 invalid inputs including misaligned pointers, invalid strings, out-of-range discriminants and an overflowing allocation. This covers the synchronous conversions exercised by these fixtures. Arbitrary aggregates carried by pending streams or futures need separate tests.

On Linux x64 the [command runner](../src/wtime_run.goose) validates raw components and compiles their core modules into a single in-memory native plan. This needs no disk cache or temporary bundle. The direct bootstrap executable still uses the interpreter. This change applies to component commands, leaving HTTP serving and raw Preview 1 commands unchanged. External native images still require explicit trust.

The runner selects the execution path before linking, running any start function or producing output. A valid module that exceeds the compiler’s current capabilities, such as a function type with 65 arguments, makes the whole component use the interpreter. The runner continues checking later modules for hard errors, including the native limit of 65 memories. A link error or trap never restarts execution. Explicit requests for native images, a cache or Spectre mitigations still require successful native compilation.

Run the [command comparison](../scripts/check_component_commands.py) against the reference CLI built from the same revision as the host capture.

```sh
python3 -B scripts/check_component_commands.py --oracle "$RUST/tools/wtime-component-host/target/debug/wtime-run"
```

With `--oracle` the script also compares four instantiation failures byte for byte. Three diagnose invalid signatures. In the fourth case the CLI reports the missing `get-str` import. The embedding supplies that import and checks the allocator signature.

Add `--capture` to regenerate the fixture from a fresh TLS host test run, or also pass `--records DIR` to reuse its recorded binaries. The comparison covers all 11 distinct valid commands smaller than 1,000 bytes containing `wasi:cli/run@0.2` and seven variations. Exact matches went from 0/11 to 11/11 for the original commands. Five variations match exactly. For unaligned and out-of-bounds pointers the exit status, output, error and guest function match. Both Linux launchers print the same native frame format. The return offsets differ between compilers. The comparison checks the Goose offsets against separate images built from the same source. Pass `--native` to require this check when the launcher is outside the build directory. Add `--strict-traces` to make both differences fail the check.

The [Rust guest comparison](../scripts/check_wasip2.py) builds eight programs with `rustc --target wasm32-wasip2` from the reference toolchain. The first is the source from `real_wasip2_component_precompiled_cwasm_round_trip_and_execution`. The additional guests exercise arguments, UTF-8 environment variables, both clocks, sleep and repeated borrowed handles in a poll. Run it with the original checkout and CLI.

```sh
(cd "$RUST" && rustup target add wasm32-wasip2)
python3 -B scripts/check_wasip2.py "$RUST" --oracle "$RUST/tools/wtime-component-host/target/debug/wtime-run"
```

All 17 checks match the expected status, stdout and stderr in each of four Goose runs per scenario. The comparison uses raw Wasm, a fresh cache shared across the scenarios, and trusted component bundles built separately by the Goose and Rust compilers. With `--oracle` it runs all 17 raw scenarios under Rust and produces the Rust bundles. Without it, both Rust steps are omitted. The reference guest runs in a fresh process with `--env CWASM_WHO=track3` and again with the default empty environment. Rust-only component consumers still reject the Goose producer fingerprint.

The [stream tests](../src/test_preview2.goose) check that writes consume permits, excess requests trap and a 70,000-byte blocking zero-fill reaches stdout intact. The [file-backed checks](../src/test_preview2_files.goose) also verify the full 70,000-byte file and the request limit. On Linux x64, the [host imports](../src/wasi/linux/stdio.goose) support standard stream readiness, terminal detection and reads of up to 64 KiB. Polling combines timers and standard streams and preserves duplicate indices. The host checks output readiness before granting a 64 KiB permit. A write can still block if less capacity is available. The [bootstrap variant](../src/wasi/stdio.goose) reports inherited stdin readiness as unavailable. Both hosts support buffered input.

The original nonblocking stdin component from the TLS capture now runs on Linux x64. The command comparison keeps an empty pipe open, repeats with a closed pipe and then with a filled pipe. All three match Rust. The Rust guest comparison also checks a 76,800-byte file split into reads of 65,536 and 11,264 bytes, delayed input on a pipe, and a pseudo-terminal. The guest must echo the input before the writer closes.

The [random interfaces](../src/wasi/random.goose) use the Store's WASI random source. The insecure byte and word calls share a separate sequence, and repeated `insecure-seed` calls return one cached pair per Store. The [embedding tests](../src/test_preview2_random.goose) run two binaries captured by the TLS host tests at `2fe6f48`. The inputs in [tests/fixtures/wasi](../tests/fixtures/wasi) are the original bytes from the following two tests.

| Fixture | Rust test | Checks |
| --- | --- | --- |
| `random-store.wasm` | `remediation_regressions.rs` finding 20 | Three Stores on one linker, seeded 1111, 2222 and 1111. Compare both seed words, the next insecure word and 16 bytes with Rust. Check rejection above the 16 MiB request cap. |
| `random-terminal.wasm` | `wasi_http_sockets_async.rs` test `wasi_p2_random_insecure_and_cli_terminals` | The guest checks byte count, a nonzero first word, distinct words, cached seeds and terminal masks 0 and 3. |

The Rust guest comparison compiles the random assertions from `real_wasip2.rs` separately and as part of the full guest. It checks HashMap behavior, distinct `get-random-u64` results and a nonzero `getentropy` buffer.

### Preview 2 files on Linux x64

The [filesystem adapter](../src/wasi/filesystem.goose) serves `wasi:filesystem/types` and `wasi:filesystem/preopens` for component commands. Supply `--dir HOST::GUEST` or `--ro-dir HOST::GUEST` before the module. Omitting `::GUEST` preserves the host path as the mount name. No directories are preopened by default. The [build script](../scripts/build.py) links [private descriptor operations](../src/aot/support/runner.goose) into the Linux x64 runner with a temporary Goose compiler. The public compiler omits that library. The direct bootstrap artifact has no directory handles.

Each mount pins a directory. Relative opens use Linux `openat2` with `RESOLVE_BENEATH` and `RESOLVE_NO_MAGICLINKS`. Path mutations resolve the parent before operating on its final entry, including both sides of rename. Timestamp changes use `utimensat` with `AT_EMPTY_PATH` (Linux 5.8 or newer) on a pinned descriptor. File and directory streams retain independent descriptors.

The [embedding tests](../src/test_preview2_files.goose) call all 30 filesystem functions through the [re-export component](../tests/fixtures/wasi/filesystem.wasm) from Rust's `native_component.rs`. Cases cover three preopens competing for two handles, ten failed opens with a process limit of 12 descriptors, reuse after drop, stream and cursor survival after parent drop, and zero-fill. To compare with the original host, set `GOOSEW` and `WTIME_AOT_BIN` to the bootstrap tools and run the [filesystem comparison](../scripts/check_wasip2_files.py).

```sh
python3 -B scripts/check_wasip2_files.py "$RUST"
```

The script runs six upstream tests, checks the regenerated component bytes and compares the called method names against the reference host. A temporary copy of the Rust harness produces 22 observations for direct comparison, including positional reads and writes, EOF, hard link identity, a symlink timestamp change that leaves its target untouched, and error codes after dropping a parent descriptor. All 22 match locally. Method coverage alone leaves other combinations of rights, flags and errors unverified.

The [open-at return fixture](../tests/fixtures/wasi/open-return.wasm) comes from `wasi_p2_open_at_succeeds_at_exact_handle_limit_and_does_not_leak_fd_on_retptr_trap`. A preopened directory occupies one of two handle slots. The guest opens and drops a file in the other slot, repeats 32 opens with an out-of-bounds result pointer, then opens and drops the file again. Each failed delivery must restore the handle count and release the file descriptor. The process has a 12-descriptor limit. The `--host` capture in [check_component.py](../scripts/check_component.py) checks this fixture and the 13 synchronous call fixtures against the Rust binaries.

Two of the three large Rust components previously stopped at the missing filesystem import now complete. The [comparison](../scripts/check_wasip2.py) compiles the original sources and checks the guest and host results.

| Rust guest | Checked behavior |
| --- | --- |
| `real_wasip2.rs` | Environment and stdin, clocks and random data, 6,000 bytes on stdout, append, seek, timestamps, truncate, 80,000-byte round trip, nested directories, copy, rename, read-only mount, traversal denial, internal and escaping symlinks, and separate exits 0, 1 and 42 |
| `v070_ecosystem_e2e.rs` | Unicode round trip, read-only mount, 131,072-byte round trip with FNV-1a checksum `de3723a22eaee325`, rename, directory iteration, deletion, and prime sum 5,736,396 |

### Preview 2 sockets on Linux x64

The [socket adapter](../src/wasi/sockets.goose) denies network access by default. Use `build/wtime-run --allow-loopback app.wasm` for loopback traffic. The broader `--allow-net` grant allows arbitrary IP destinations and binds. Name lookup handles numeric addresses and `localhost` directly. The [Goose resolver](../src/wasi/resolver.goose) checks the network grant before reading `/etc/hosts` or querying the nameservers in `/etc/resolv.conf`. An HTTP host grant permits lookup for that name. Sending still requires the configured port. The default socket quota is 64 per context. Streams and socket pollables retain their socket until the last handle drops.

The [Linux host](../src/aot/support/runner.goose) uses nonblocking sockets. The [stream adapter](../src/wasi/socket_io.goose) buffers up to 64 KiB of pending TCP output per socket. Socket readiness, timers and standard streams share the Preview 2 poll list. Blocking TCP reads and writes have a 30-second limit. The bootstrap executable lacks the native socket imports.

The four network runs in [the Rust guest comparison](../scripts/check_wasip2.py) use the original `net_guest_wasm` source from `real_wasip2.rs`. Both CLIs run the denial checks, UDP round trip, localhost lookup, TCP listener, timed read and TCP echo with both grants. All traffic stays on loopback. The [embedding tests](../src/test_preview2_network.goose) use three re-export or command fixtures from the Rust host capture at `2fe6f48`.

| Fixture | Rust source | Checks in Goose |
| --- | --- | --- |
| `network.wasm` | `wasi_http_sockets_async.rs` | Original TCP, UDP, lookup and quota exports with access denied, loopback enabled and a two-socket cap |
| `tcp.wasm` | `remediation_regressions.rs` findings 7, 9 and 10 | Backlog changes before and after listen, connect after bind, nonblocking writes to a slow reader with all 2,097,289 bytes compared, and a one-socket cap held by the surviving input stream |
| `udp.wasm` | `remediation_regressions.rs` findings 11 and 12 | Single-use batch permits, rejection of stale streams, and delivery from a different peer on the original port after disconnect |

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

For multiple system answers the host asks the kernel which source address
it would use, without sending a datagram. The ranking follows
[glibc's default address selection](https://codebrowser.dev/glibc/glibc/nss/getaddrinfo.c.html)
for reachability, matching scope and label, precedence, destination scope
and IPv6 prefix length. Ties retain provider order. Interface flags, IPv4
subnet prefix ranking and custom `gai.conf` rules are outside this comparison.
The [Preview 2 comparison](../scripts/check_wasip2.py) checks addresses in
order under both `--allow-net` and `--allow-loopback`. It selects configured
loopback aliases and, where available, local synthetic names, including
`_gateway`. On the development host the two runners agreed on all eight
queries, including upper-case variants and denied access.

DNS uses connected UDP and retries a matching truncated response over TCP to the same server. Both address families and their retries share one second per nameserver, with at most three nameservers and 32 addresses. The loopback test checks the TCP query, split and incomplete responses, a stalled length prefix, and a mismatched UDP question. The last `search` or `domain` directive in `/etc/resolv.conf` supplies up to 32 suffixes. The resolver tries the bare name first when it contains at least `ndots` dots (default 1, capped at 15). A trailing dot always suppresses expansion. Negative answers advance to the next candidate. The entire lookup shares a three-second cap and any earlier caller deadline. The loopback fixture checks the order of ten candidates, including the fallback after two negative suffixes.

### Runner fuel and deadlines

`wtime-run --fuel N --epoch-ms M MODULE.wasm` applies a single budget across core module initializers, guest calls and nested calls such as canonical ABI allocation. `wtime-run serve` accepts the same options and starts a fresh budget per request. Embedders can pass `wrt::ExecutionLimits` to `wrt::set_execution_limits` or assign `HttpServerConfig.limits`. The [spin component](../tests/fixtures/conformance/spin.wasm) comes from the Rust native component test for fuel and Spectre. The Goose test checks that a 100,000-iteration call exhausts 50 fuel units and that a smaller call succeeds after replenishment. It covers the fuel assertion only.

Run `python3 -B scripts/check_run_limits.py --oracle /path/to/rust/wtime-run` to compare against Rust `2fe6f48` on Linux x64. Both runners matched all 39 minimum fuel amounts at the boundary and one unit below it. Two cases distinguish a struct published only after a guard from a struct published on both paths. Ten command cases check startup, terminating and nonterminating loops, interruption and a Preview 2 command that requires nine units. The failure checks compare the message and presence of a backtrace. Native frame offsets can differ between compilers.

The [Goose meter](../src/runtime/budget.goose) estimates the cost of the first optimized block at function and loop entry. It recognizes small straight-line callees, constant arguments, dead branches and some redundant loads. Rust uses the instruction counts from its optimizing compiler. Other workloads can have different thresholds. Exact accounting across optimizations would require the same lowering and optimization decisions. The separate `wtime-cli` instruction limit continues to count source instructions per invocation.

Run `python3 -B scripts/check_indirect_fuel.py --oracle /path/to/rust/wtime-run --images` to check call sites separately. All 81 raw thresholds now match Rust `2fe6f48` and `6946bfe6`, up from 29 before accounting for the caller’s use of the result. The 66 core programs cover direct and indirect calls, branches, discarded values and repeated calls through private, exported or modified tables. The 15 component cases also exercise globals and computed offsets. Both core producers passed on both hosts at the threshold and one unit below. Goose ran both component producers. Rust ran its own bundles only because it checks the producer fingerprint.

The meter tracks one small helper that returns an i32 and distinguishes the cost of a possible effect from the cost of computing a result. A comparison can fuse with a branch. A discarded load still executes and can only lose its charge when it is a constant in-bounds access to unshared, locally defined memory. In small modules the metered x64 compiler can call a leaf directly when the slot is fixed, the table is private and untouched, and the declared type matches. The interpreter checks the actual slot and target before skipping the leaf’s entry charge. Dynamic calls still pay for dispatch and for the selected function. In an incremental build, adding a table write in the start function forces the indirect caller to recompile. When the resolved call was the last direct call to the original target, the target also needs a different return address layout and only the other leaf can be reused. Keeping a direct call in the initializer preserves both leaf layouts. The comparison checks one and two reused bodies respectively, identical bytes to a clean build and the updated result on both hosts.

The deadline uses the host clock. The interpreter checks entries, loops and long straight-line sequences. The host checks polls and caps socket waits and atomic sleeps. Expiration is cooperative. A blocking system call without a timeout, including a write to a full standard output pipe, can delay cancellation. The zero-millisecond deadline expires immediately in Goose. A short command can finish before Rust’s timer thread runs.

### Optional system TLS on Linux

The default build follows the Rust runner with its `tls` feature disabled.
Build a second host when you want HTTPS. Linux x64 and Linux ARM64 use
the system dynamic loader and the OpenSSL 3 runtime. The build needs
neither OpenSSL headers nor a C compiler.

```sh
python3 -B scripts/build.py --system-tls --target wtime-run --out-dir build/tls
build/tls/wtime-run --allow-loopback --tls-ca-cert ca.pem fetch.wasm
build/tls/wtime-run serve --addr 127.0.0.1:8443 --tls-cert chain.pem --tls-key key.pem server.wasm
```

The [Goose adapter](../src/wasi/linux/tls.goose) reads the supplied PEM files
once. Supply the leaf certificate first, followed by any intermediate
certificates and a separate, unencrypted private key. Use repeated
`--tls-ca-cert` arguments to add roots. The CLI embeds the 121 public roots
from the Rust runner's locked `webpki-roots` 1.0.9. The host ignores
`SSL_CERT_FILE` and `SSL_CERT_DIR`. One anchor has an extra permitted
DNS subtree (`.tr`). The client checks that restriction against every
non-anchor certificate in the [verified chain](https://docs.openssl.org/3.5/man3/SSL_get_peer_cert_chain/)
before sending application data. A Goose embedder can set
`ctx.tls.default_roots = false` before calling `tls_add_root` to trust
only its supplied roots. The normal hostname and network grants still
apply. HTTPS requests do not fall back to plaintext.

The [root exporter](../scripts/sync_tls_roots.py) checks the source archive
against the digest in Rust `6946bfe6`, then verifies each certificate and
the external constraint. To reproduce the check offline after building
the Rust TLS host, run the following command. The Goose build uses the
checked-in data and copies [LICENSE.roots](../src/tls/LICENSE.roots)
next to the optional runner. Include it when distributing that runner.

```sh
python3 -B scripts/sync_tls_roots.py --check "$HOME"/.cargo/registry/cache/index.crates.io-*/webpki-roots-1.0.9.crate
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

To compare with the TLS-enabled Rust host, set `RUST` to a checkout of
`6946bfe6`. Use a separate Cargo target directory to preserve the default
reference binary.

```sh
export CARGO_TARGET_DIR="$PWD/build/rust-tls"
reference="$RUST/tools/wtime-component-host"
(cd "$reference" && cargo build --locked --features tls --bin wtime-run)
for target in reactor_http_tls streaming_https_server wasi_p3 http2_protocol; do
  (cd "$reference" && cargo test --locked --features tls --test "$target" -- tls https --test-threads=1)
done
python3 -B scripts/check_tls.py --runner build/tls/wtime-run --bin-dir build --harnesses \
  --oracle "$CARGO_TARGET_DIR/debug/wtime-run"
```

The [loopback checks](../scripts/check_tls.py) generate ephemeral test
certificates and use the original command and handler fixtures. They
compare five TLS request errors and five server file errors. Native
instruction offsets vary by compiler. The checks also exercise 16
concurrent streams, a 256 KiB checksummed upload, event streaming with
trailers, connection reuse, client cancellation, slow TLS records,
shutdown during a stalled handshake and Preview 3 with a private CA.
The six Rust tests run in Rust. The Python peer and Goose harnesses
exercise corresponding public behavior independently.

### Preview 2 HTTP on Linux x64

The [HTTP linker](../src/wasi/http_types.goose) registers the 52 functions of `wasi:http/types` and `wasi:http/outgoing-handler` at 0.2.0. The [client](../src/wasi/http_client.goose) defaults to denied access. It supports the socket grants above, plus exact host and optional port grants from `wwasi::allow_http_host`. The default limits per context are 64 active requests, 256 fields per header section, 64 KiB of headers and 16 MiB per body.

The Preview 2 and 3 clients share the resolver above. They try permitted addresses in order until a connection succeeds or the connect budget runs out. Time spent resolving the name counts against that budget. No request bytes are sent during address selection. Run `python3 -B scripts/check_http.py --oracle "$RUN"` with Rust's `wtime-run` to compare the original command guest on a numeric address, then on `localhost` with only IPv4 or only IPv6 listening. The test reports an exclusion for a family absent from the local resolver.

The client drives nonblocking transfers when the guest gets a future or polls it. Each Preview 2 context keeps up to eight idle HTTP connections per origin, 64 total, for up to 30 seconds. A connection with unread bytes, a closed peer, an EOF-delimited response or a CONNECT tunnel cannot return to the pool. After a reused connection fails before the first response byte, the client can retry once on a fresh connection for GET, HEAD, OPTIONS, PUT, DELETE and TRACE. Method names are case-sensitive. Request options can shorten the host's connect and I/O deadlines.

Run a handler with `build/wtime-run serve --addr 127.0.0.1:8080 --no-http2 tests/fixtures/wasi/http-incoming.wasm`. The [listener](../src/wasi/http_server.goose) polls up to 64 clients by default and creates a fresh Store for each request. It can read a second request from bytes already buffered on a connection. HTTP/1.1 connections stay open for up to 100 requests with a two-second idle timeout. HTTP/1.0 connections close after one response. Embedders can pass `HttpServerConfig` to `serve_http_with_options` to change those limits. The [embedding API](../src/wasi/http_handler.goose) also accepts an in-memory request. Use `wwasi::each_header` to iterate the response fields and trailers.

The commands below replay eighteen HTTP component fixtures captured from Rust `2fe6f48`. The host capture compares the original bytes, allowing only the embedded loopback port to vary in the command fixture.

```sh
python3 -B scripts/test.py
python3 -B scripts/check_http.py --oracle /path/to/rust/wtime-run
```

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

The [CLI comparison](../scripts/check_http.py) checks six startup failures, two invalid pool limits, stdout, stderr and status for the command, and selected status, header and body assertions for 91 server exchanges. The [embedding checks](../src/test_preview2_http.goose) use the Rust re-export components to drive the host API. The [response writer](../src/wasi/http_send.goose) sends a blocking flush after the guest sets its response. It counts flushed bytes toward the body limit and closes truncated responses without a terminating chunk.

Choose the listener count with `--workers N` or `HttpServerConfig.workers`. The default is one. Zero uses Linux CPU affinity and may differ from Rust under CPU quotas. The connection limit bounds the number of workers. With multiple workers the [coordinator](../src/wasi/http_workers.goose) divides that limit, grants requests against one total and sends the same shutdown deadline to every worker. Each worker keeps its own persistent connections. The [private runner](../src/aot/support/runner.goose) forks a process per active request to isolate blocking guest calls. This adds startup cost and means the workers have separate address spaces, unlike Rust’s worker threads.

Enable pooling with `--pooling` (limit 1,000) or `--pooling-max-instances N` (positive 32-bit integer). In an embedding, set `HttpServerConfig.pooling_max_instances` to a nonzero limit. Each request reserves one Store and the core instances, memories and tables counted during prelinking. All workers share the [pool](../src/wasi/pool.goose). A request that cannot obtain capacity returns 500 and the listener returns capacity after reaping each handler.

The [timer comparison](../scripts/check_precompiled.py) adds two memories to `http-drain.wasm`. With three slots, `/fast` succeeds and `/slow` fails when it needs the bridge for its timer. Both work with four slots. HTTP errors expose the same display text as C calls. A native guest backtrace used to change the response size from 63 bytes to 129. The raw component and the Rust bundle now match all 16 HTTP/1.1 and HTTP/2 comparisons across both paths and limits.

Goose reuses a pristine Store allocation through Linux copy-on-write, with backing storage for the value stack, call frames and 256 KiB for the first flat memory. Guest state lives only in the request process. Rust has a separate Engine allocator with independently configurable pools and warm slot retention. The [pool comparison](../scripts/check_precompiled.py) extends `http-framing.wasm` with a third core module. Four memories or tables exhaust a three-slot pool on the first request. Five in a single module prevent startup, including four definitions plus one import. Validation records each module’s counts in depth-first order for both interpreted and native plans. Prelinking charges definitions once per instantiation, so unused modules consume no slots. Across raw Wasm, Spectre, the disk cache and bundles from each compiler, matching results improved from 28/60 to 60/60 against Rust `2fe6f48`. The independent Rust allocator settings, the maximum size of a core instance, and GC heap and async stack limits remain unverified.

Import `wasi.http_server` and `wasi.http_workers` to call `serve_http_with_metrics` on an existing listener or `http_listen_with_metrics` to bind one. Both accept the same arguments as their counterparts plus an `HttpRequestMetrics` callback. The calling process delivers callbacks serially. Copy borrowed text fields before returning if you need to keep them. Durations use nanoseconds and an empty error field indicates no diagnostic.

Use `serve_wasi_http_fallible` or `http_listen_fallible` to supply a context factory followed by the metrics callback. The factory receives fresh request settings as `Preview2&` and an argument and environment buffer as `wrt::Store&`. It can change HTTP and socket limits, configure network access, add directory mounts and call `wasi_add_arg` or `wasi_add_env`. The server copies these settings into the request process. A `ComponentError` from the factory closes the connection with status 500 without starting the guest. The listener releases its copies of directory descriptors on both success and failure. Each worker process has its own copy of any state captured by the factory. Use the coordinator’s metrics callback to maintain shared totals.

The [upload decoder](../src/wasi/http_upload.goose) reads at most 8 KiB at a time and reuses the decoded buffer after consumption. Byte limits include bytes the handler has already read or discarded.

On Linux x64, `wtime-run serve` polls SIGINT and SIGTERM alongside the listener. It stops accepting work, drains active handlers and cancels and reaps any still running after `--shutdown-timeout-ms` (default 30,000). Embedders can pass a readable descriptor in `HttpServerConfig.shutdown_fd` and retain ownership of it. The CLI alone changes the signal mask. The `http-sse.wasm` test signals after the first event. A normal shutdown sends both events and the trailer. A 20 ms timeout cuts the response short. These outcomes match with two workers and automatic worker selection. A separate timing probe under load sent SIGTERM 15 ms after submitting a request with a 50 ms timer and allowed 60 ms to drain. Before prelinking, Rust completed the response and Goose cancelled it in both multi-worker configurations. The server now compiles the component and checks its imports before starting workers. Request processes inherit the prepared plan and Preview 2 type IDs. In three subsequent paired runs per configuration both implementations completed all six responses with status 200. This is a timing observation under variable load, separate from the event-driven shutdown tests.

Use `--access-log` to print one line per request on stderr. The listener reports the zero-based worker ID, the request protocol, method, path, status, duration and wire byte counts. A cancelled request logs status 499 and zero outgoing bytes even when a partial response reached the client, matching Rust. Tests check the duration format and compare other fields, including errors, chunked uploads, a 100 Continue response and pipelined input.

Run `python3 -B scripts/check_http_errors.py /path/to/rust-checkout` to compare response failures against Rust `2fe6f48`. The [test](../scripts/check_http_errors.py) instruments a temporary copy of the Rust integration client to print the payload before its helper discards it. It compares all seven codes and payloads, covering the 8,192-byte limit on fixed and chunked responses, the 512-byte header and trailer limits, an unsupported transfer coding, invalid UTF-8 and premature EOF. The original implementation matched one case. All seven now match. Separate embedding tests feed a chunk that crosses the request quota and check that read and skip errors retain the limit after dropping the input stream, consuming the trailer future and changing the host configuration. These last checks use the Goose host alone.

### Cooperative Preview 2 component calls

The [scheduler](../src/component/tasks.goose) can run synchronous lifts alongside asynchronous calls in the interpreter and Linux x64 native Store. Use `wcomp::poll_sync_interface` for one outstanding call per Store. A nonnegative return time means the host is still waiting. Poll again at that deadline with the same Store and instance. The host can set `result.pending` and return a token in `result.bits`. The next callback receives the token and the original arguments. The guest sees the completed value only after the callback succeeds.

The [four-Store example](../src/test_preview2_concurrent.goose) prepares one component and uses `wwasi::copy_preview2_types` to share its linker's type identities. Each Store gets separate grants, streams, limits and live resources. `wcomp::run_concurrent` polls all four on one thread. Preview 2 checks descriptors every millisecond while waiting and sleeps up to ten milliseconds for timers, subject to the epoch deadline. For a native lift, [the Store](../src/wasi/store_machine.goose) keeps the guest stack and active continuation chain in that instance while a host import is pending. The poller returns to the host before writing any guest result. On completion it validates the results, copies pending memory changes and resumes the same stack. On cancellation it unwinds the stack through the host error path. Poll through completion or cancel and poll once more before releasing the instance. Arbitrary blocking host calls and nested lifts cannot yield through this API.

Run `cargo test --locked --test wasi_http_sockets_async` in the Rust component host and `python3 -B scripts/test.py` here. The following two checks use the same guests.

- Each command waits 80 ms and issues a GET to a server that delays its reply by another 80 ms. The [server test](../scripts/check_http.py) checks for at least two overlapping requests and completion within 520 ms. The blocking version took 645 ms with one request at a time. Cooperative calls took 162–164 ms with all four in flight in local interpreter and native runs. All four outputs were distinct and each Store finished with zero live handles, messages and requests. A separate cancellation during a timer checks release of frames, native stack ownership, borrows and pending arguments.
- The [typed scalar test](../src/test_component_async.goose) uses Rust's original `double-inc` component. It cancels a call while a scalar result is pending and checks delivery of the cancellation token exactly once. On reuse, the two synchronous import calls each yield and resume with their own token. The result progresses from 22 to 32 to 42.

### Preview 2 HTTP response flushes

On Linux x64 an attached HTTP/1.x response can have one partially sent frame. The [sender](../src/wasi/http_send.goose) remembers the next wire byte and the original write deadline. Subsequent flushes coalesce. A poll, a permit check or a blocking upload read advances the send. The next write permit stays at zero until the socket accepts the entire frame. Framed bytes count toward the guest’s quota even during a partial send. A handler that immediately finishes can still send one fixed-length response.

In the Rust component host, `cargo test --locked --lib stalled_body_io_does_not_busy_spin_or_leak_wakers_and_tracks_flush_and_limits` passes. The [Goose embedding](../src/test_http_flush.goose) and [socket tests](../scripts/check_http.py) cover four cases in `scripts/test.py`.

- With a full socket and a 16-byte quota, a 10-byte write withholds readiness through 32 flushes and then grants six bytes. A separate 64 KiB write forces a partial send. The reader checks both chunks byte for byte. Previously the host returned a six-byte permit before draining the first chunk.
- A client withholds its last two upload bytes until it receives the first 64 KiB response chunk. Previously the read timed out after five seconds with no response bytes. Both directions now complete.
- When the client never reads, a 500 ms deadline wakes the writer with a stream error. The test allows three seconds for the process to exit.

The Goose tests observe readiness, deadlines and wire bytes. Rust also checks internal wake counts. Goose advances writes during host calls and in the handler’s final send. There is no independent writer while the guest computes. Remaining HTTP work includes nonblocking HTTP/2 flush progress, other error payloads and exact debug strings for underlying I/O failures. These checks cover part of the 52 functions.

## WASI Preview 3 and asynchronous component calls

The command runner selects Preview 3 when a component exports a compatible `wasi:cli/run@0.3.0` instance or imports a Preview 3 WASI interface without exporting a Preview 2 command. It looks up the interface's `run` first and then a top-level `run`. It shares environment, terminal and exit handling with Preview 2. The random interfaces have separate rules for seed handling and request limits.

Run the paired CLI checks with the original Rust host built from `2fe6f48`.

```sh
python3 -B scripts/check_wasip3.py --runner build/wtime-run \
  --oracle "$RUST/tools/wtime-component-host/target/debug/wtime-run"
```

All 22 CLI results matched the Rust status, stdout and stderr. Three execute commands. Nineteen are libraries whose expected diagnostic is a missing run export after successful linking. The [CLI](../src/test_preview3.goose), [filesystem](../src/test_preview3_files.goose), [network](../src/test_preview3_network.goose) and [HTTP](../src/test_preview3_http.goose) embedding checks in `scripts/test.py` exercise the actual exports. The [capture check](../scripts/check_component.py) matches the binaries under `tests/fixtures/wasi/p3-*.wasm` to the inputs from the Rust host test suite.

| Fixture | Rust source | Checks |
| --- | --- | --- |
| `p3-hello` | `v070_production_server.rs` | A byte stream sent to stdout, a completion future and an async command result |
| `p3-cli` | `wasi_p3.rs` | Score 321 from three arguments, two environment entries and no cwd. Input, stdout and stderr bytes, zero remaining handles and buffered items, then exit 42 from the same instance |
| `p3-random`, `p3-entropy` | `wasi_p3.rs` | Stable seed pairs and independent Stores, OS entropy under deterministic seeds, equal seeded insecure words and a 16 MiB clamp including a request for the largest u64 |
| `p3-clocks`, `p3-timers` | `wasi_p3.rs` | Signed seconds and nanoseconds, positive resolutions, no terminals by default. Six Stores wait for 40 ms on one thread. Each reports at least 30 ms and the group finishes in under 210 ms |
| `p3-files` | `wasi_p3.rs` | A writable preopen, rejection of a parent path to an existing file, directory creation, file write, stat, readback, directory stream, cleanup and task return of `hello-wasi-0.3` |
| `p3-readonly` | `wasi_p3.rs` | A read-only preopen, sync and sync-data, a failed write completion, 150,000 bytes read in chunks, a symlink target and 140 unique directory entries plus a non-UTF-8 filename |
| `p3-writers` | `wasi_p3.rs` | Open writers for stdout, positional writes and append. Completion stays pending through multiple writes. The test checks the final bytes and cleanup |
| `p3-start` | `real_wasip2.rs` | Prepared instantiation calls stdin once from the start section and creates the stream and completion future |
| `p3-semver` | `real_wasip2.rs` | A command exporting version 0.3.0 runs with an empty output and status zero |
| `p3-sockets` | `wasi_p3.rs` | Denied bind, connect and lookup return mask 7. A delayed loopback peer reads `ping-p3` through EOF before replying `pong-p3`. A self-connection delivers an owned socket through the accept stream. |
| `p3-socket-api` | `wasi_p3.rs` | Bind then connect, duplicate send rejection, FIN, implicit bind, listener and receive stream lifetimes, unread accept cleanup, 4,096 bytes with a 64-item budget, UDP bytes and sender port |
| `p3-http` | `wasi_p3.rs` | A denied request returns code 15. The guest posts `req-body-03` and reads the delayed 201 response |
| `p3-http-api` | `wasi_p3.rs` | Re-exported HTTP functions, immutable options, header limits, body and trailer ownership, cancellation, connection reuse and timeouts |
| `p3-http-allow` | `wasi_p3.rs` | A port-specific grant allows localhost lookup and a GET on that port. A request to an adjacent port returns code 15 |
| `p3-handler`, `p3-patch`, `p3-auto` | `v070_production_server.rs` | Direct 0.3.0 and 0.3.1 calls, echo with and without request trailers, response fields and resource ownership |
| `p3-h2c` | `v070_integration.rs` | Plaintext HTTP/2 handler, multiplexed requests, trailers and HTTP/1.1 on the same listener |
| `p3-live`, `p3-epoch` | `v070_production_server.rs` | Streaming HTTP/1.1 handler, live headers, chunks, trailers, keep-alive and interruption |
| `p3-task` | `component_async_03.rs` | A missing task return on a void call and a duplicate return both fail. Each error unwinds its task frame |

[Polling](../src/component/tasks.goose) keeps each invocation's interpreter frames or native stack in its Store and resumes after the timer import. Top-level asynchronous lifts and re-exported async host functions can use this scheduler. Direct calls wait inline. The CLI embedding test supplies buffered stdin. Inherited Preview 3 stdin still needs a direct guest test.

### Component Model async 0.3

The [async guest checks](../src/test_component_async.goose) run eighteen original and previously adapted components plus six stream variants. Seven guests come from Rust’s `component_async_03.rs`, including [p3-task](../tests/fixtures/wasi/p3-task.wasm). Seven come from the interpreter tests in `component_async.rs`, including `task-void`. The remaining four are the [Preview 2 scalar test](#cooperative-preview-2-component-calls), a cancellation variant of the void task and two delayed callbacks.

Run `python3 -B scripts/test.py` for raw inputs and Goose-produced native bundles. Run `python3 -B scripts/check_precompiled.py "$RUST" --bin-dir build --wtime-aot "$WTIME_AOT_BIN"` for Rust-produced bundles. The same client checks both. It requires the expected native error text and a Wasm backtrace for callback failures. The second command runs all 15 Rust interpreter integration tests from a temporary copy with byte comparisons added at the seven guest construction sites. It also links a [test-only reference client](../tests/fixtures/component/async/oracle.rs.in) to the supplied Rust checkout and checks 18 task outcomes, four delayed callbacks and six stream variants.

The [stream variants](../scripts/test.py) use the interpreter builtins guest with different element types. Both Rust hosts and the Goose client check a stream without a payload or memory option, boolean normalization, valid and invalid Unicode scalars and canonical NaNs in both float widths. The f32 input starts at address 36 to catch eight-byte alignment checks. A bad second character must leave the entire write unbuffered. The Goose client also checks the event count and immediate suffix of a blocked unit read.

| Guest | Checks |
| --- | --- |
| `builtins` | Typed future and stream operations, backpressure, a dropped writer event, error-context debug string and host addition. The synchronous and polled calls return 69 and 129. A synchronous import for an async declaration fails. A host that yields twice returns 89 on resumption. |
| `callback` | WAIT on a joined reader, event delivery, callback exit and cleanup. Two calls return 104 and 204. |
| `callback-wait`, `callback-yield` | Variants of `callback` accept a host future instead of creating and closing a pair. The second returns YIELD once before WAIT. The host writes 9876 after one or three polls. The callback adds event code 4 to the delivered value and returns 9880. The Rust native host and Goose client both released every handle. |
| `interp-builtins`, `interp-context`, `interp-sum5` | The async call returns 69. The context call returns 42 and reports a backpressure underflow on the next export. Five arguments passed indirectly return 150. |
| `interp-event`, `interp-badresult`, `interp-ping` | A callback returns 781. An unaligned future buffer and a missing host result trap with the interpreter or native diagnostic. A synchronous import for an async function fails to link. The error includes the provided and required signatures. |
| `nested`, `realloc` | A sibling cannot drop a raw future handle. Calling a builtin during realloc fails before changing backpressure. |
| `rollback` | Missing host results trap. An invalid Unicode argument restores the preceding owned resource. Dropping the saved handle calls the destructor once. |
| `p3-task` | Both ordinary calls and polling reject a missing void return and a duplicate return. Each failure leaves the task stack balanced. |
| `task-void`, `task-cancel` | The first binary is the unmodified guest from `remediation_per_task_return_stack_double_return_and_missing_void_return` in Rust’s `tools/wtime-component/tests/component_async.rs`. The second replaces its single canonical declaration `09 01 00 00` with `05` and adjusts the section size. The same guest now calls `task.cancel` zero, two and one times. |
| `wait` | A blocked read commits 9876 before the guest resumes with event code 4. Waiting on an empty set traps. An empty poll zeroes both words and rejects an unaligned pointer. |

The final optional argument to `linker_func` supplies parameter labels for diagnostics. A function import can link with different parameter labels. Record labels and the async flag still affect compatibility. The [reference client](../tests/fixtures/component/async/oracle.rs.in) checks Rust’s interpreter and native errors for synchronous definitions of `ping` and `host-add`. Goose checks the same text on raw and bundled guests. The longer message uses 255 bytes. Component errors still truncate at 256 bytes and formatting of unusual labels and nested types needs wider comparison.

The host can return a pending result from a cooperative lowered call. The adapter retains the lifted arguments and transfers until completion. The scheduler supports timers and explicit polling. The [waitable sets](../src/component/events.goose) queue read, write and subtask events in delivery order. Use `schedule_subtask` and `poll_subtasks` for independent host children. Each turn polls eligible children once. Retained tuple and string results survive arena compaction until taken or dropped. The guest can cancel or drop a subtask handle in its own scope. Generated async lowers still run to completion or park their caller. They do not independently schedule a child. A polled callback can return YIELD or WAIT and release its guest stack until the next poll. Polls without an event do not count against the 65,536 callback step limit. The [chain client](../src/test_chains.goose) parks nested canonical calls at a pending host import. The synchronous chain returns 35 after three pending host calls. The callback chain returns 127 after two pending calls and a callback yield. Each case checks cancellation and failure followed by a successful retry on the same Store. These cases cover separate core instances. Reentry into the same busy native module and independent network progress are outside this comparison.

The host and guest channel checks run in the same client. They exercise overlapping capacity-three and capacity-six byte streams, a zero-capacity handoff, cancellation before and after read delivery, writer wakeups, reader drop, a reserved future under full buffer pressure, rendezvous cancellation, and subtask state and result transitions. They require zero live handles, buffered items, retained bytes and queued events at the end. Guest reads and writes validate the requested range before blocking, staging a partial write or returning a dropped status. A unit future can block and deliver its event without a memory option. Guest writes stage one item on a full stream. Host byte writes can stage a slice and the completion event reports how much was accepted. Preview 3 streams reserve one slot for completion when space is available.

On Rust `2fe6f485`, run `cargo test --locked --test component_async` and `cargo test --locked --lib async_abi::` in `tools/wtime-component`. The reference passed 15 integration tests and four library tests. The native reference passed all ten tests with `cargo test --locked --test component_async_03` in `tools/wtime-component-host`. The Goose checks cover selected transitions from those tests. The [channel host API](../src/component/channel_host.goose) and [reactor test](../src/test_reactor.goose) now exercise the buffer wakeup and both readable-drop checks. These are Goose adaptations of the assertions. The Rust closures and thread synchronization primitives remain specific to that implementation. The two void-task guests also ran through Rust’s interpreter and native host. Duplicate task resolution is a runtime trap in the interpreter and a canonical ABI error in the native host. A single cancellation returns a canonical ABI error on both paths.

Host code can call `pull_items` on a buffered scalar stream after writing bytes. For a stream of owned resources, register a nonzero host callback ID with `stream_set_on_readable_drop` before using `push_owned`. Pass the same dispatcher to `close_stream`. It receives the undelivered values after the reader closes, including staged items. Registration after closure calls the dispatcher immediately with an empty slice while the writer exists. An accepted owner moves to a fresh table ID. A failed transfer restores the previous IDs and cancelling a blocked single-item write restores the staged ID. The API covers flat owned handles in local channels. Nested resource values and arbitrary host-produced records still need separate transfer handling.

On Linux x64 with memory views, `register_buffer_waker` retains a reactor waker until the next release of capacity. Use the returned token to cancel with `unregister_buffer_waker`. Zero means registration failed. `release_native` releases outstanding registrations. Interpreter-only users should call `release_buffer_wakers` before dropping an instance with pending registrations. The reactor test cancels one registration, closes both caller references and checks that only the second reactor receives one wakeup across two reads.

Preview 3 file streams use the Linux descriptor operations from Preview 2. Reads and writes progress on demand. A blocking system call can still delay other tasks. Unexercised file methods and exact error payloads remain unverified.

The host capture compares fixture bytes separately from execution. The 21 Rust test names starting with `wasi_p3_` use 18 distinct binaries, of which 17 are in the Preview 3 fixture set, including the missing-import check shared with Preview 2. Looking for embedded `wasi:…@0.3.` names as well includes CLI subprocesses and tests with other names. That broader check matches 24 of 28 distinct binaries, including the 10 ms variant used by the precompiled CLI server test. The four remaining inputs involve TLS. The scanner can also find names in embedded data. Neither count measures assertions passed.

[Preview 3 sockets](../src/wasi/p3_sockets.goose) share address handling, resource accounting and Linux x64 I/O with Preview 2. The default policy denies network operations. The tests grant loopback only. They use the original client component plus a second binary re-exporting the socket API from four Rust tests. The Goose harness combines their cases. It uses two in-process client sockets alongside the three slots in the Rust listener quota test. After dropping the unread stream and listener, all three slots can be allocated again.

Run `python3 -B scripts/check_socket_options.py "$RUST"` to exercise the seven TCP and three UDP options in four original Rust socket tests. The Goose network tests in `scripts/test.py` exercise the same defaults, changes and rejected writes through both guest interfaces. Preview 3 snapshots keepalive and buffer settings when listening begins. Accepted streams retain that snapshot even after the listener changes or closes. Changing a live listener's backlog returns `not-supported` on Preview 3 and `invalid-state` on Preview 2. Keepalive and buffer options model the guest-visible settings. Preview 3 reads the hop limit from live Linux sockets.

Polling accepts on reads and socket creation accounts for queued connections without a separate thread. A waiting socket can still delay other tasks. Independent progress under pressure, per-port allowlists, resolver behavior beyond the controlled cases and exact system error details remain open.

### Preview 3 HTTP client on Linux x64

The [HTTP client](../src/wasi/p3_http.goose) shares HTTP/1.x framing, pooling and deadlines with Preview 2. When constructing a request or response, the producer retains its writer. A local consumer can read the original stream and trailers independently. Its status future forwards a value or closure to the producer. Dropping an unconsumed message completes the producer and releases the readers.

The [loopback checks](../scripts/check_wasip3.py) in `scripts/test.py` exercise the three fixtures above. They cover cases from the five plain HTTP and hostname-grant tests in Rust's `wasi_p3.rs`. The client waits for a pending trailer error before connecting and reports it to both callers. Cancelling a parked send through the Store after the request reaches the wire closes the socket and resolves the producer with connection-terminated. Four requests reuse two connections despite an unannounced close. Tests also pass stdin as a request body, read a chunk containing a literal zero-chunk delimiter after a 100 response, check the trailer, and distinguish four 80 ms gaps under a 260 ms timeout from a 450 ms stall under a 100 ms timeout.

Network sends currently collect each message body before serialization and buffer the response before returning. Polling a parked send checks readiness on a timer. An empty stdin pipe or TCP receive stream leaves the upload pending. The next poll can observe cancellation or consume newly available bytes. The local tests cancel a send while its stdin writer stays open, resume another with ten delayed bytes and exercise an empty TCP upload before a peer sends 4,096 bytes. Filesystem reads can still delay a poll. Rust cancels by dropping the send future. Goose callers set the Store cancellation flag and poll once more. The explicit HTTP/2 adapter is described below. For HTTPS, build the [TLS host](#optional-system-tls-on-linux). General future payloads and exact error details remain open.

### Preview 3 HTTP serving on Linux x64

The [listener](../src/wasi/http_server.goose) selects the Preview 3 linker for a compatible `wasi:http/handler@0.3.x` export. The [handler](../src/wasi/p3_http.goose) takes ownership of the response at `task.return`. A guest can keep running to write body chunks and trailers, then await the completion future. The transport omits the final chunk if an epoch deadline interrupts a committed response. An embedding can call [run_http_handler](../src/wasi/http_dispatch.goose) directly with request fields and trailers. The [direct checks](../src/test_p3_handler.goose) run five calls and verify channel cleanup and any retained guest handles.

```sh
python3 -B scripts/check_http3.py --runner build/wtime-run \
  --oracle "$RUST/tools/wtime-component-host/target/debug/wtime-run"
```

The [server comparison](../scripts/check_http3.py) checks response bytes and access logs for 29 HTTP/1.1 requests including 24 concurrent clients, a chunked upload and a HEAD between two GETs. It requires the first chunk before the guest finishes sleeping. Durations and the worker selected among four listeners can vary. Three further cases check a 60 ms Preview 3 deadline, a concurrent Preview 2 request with a 2 s deadline, and shutdown of a non-yielding Preview 2 guest without fuel or epoch limits. The CLI test waits for the first keep-alive request’s access log before sending the non-yielding request and starting the original 40 ms delay before shutdown. The CLI test uses separate processes. The Rust embedding test shares one Engine between servers, which remains unverified in Goose.

Two additional Linux cases pause the Goose listener to make the shutdown signal and the next keep-alive request ready together. With one local worker, the listener reads the queued request once. It checks the drain deadline again before starting the handler. With zero grace the peer closes without starting a second handler. With 180 ms the handler runs and returns HTTP 500 on interruption. Rust can process either event first in this forced race. The comparison with Rust retains the 40 ms interval.

At the drain deadline the listener half-closes the control channel. The interpreter checks for this event every 4,096 interpreter steps (including inside register loops) in request workers. It can unwind a CPU loop and send an HTTP 500 before the listener reaps the worker. After 100 ms the listener forcibly cancels any remaining handler, including one blocked in a host call. This extra interval can extend shutdown. General cooperative cancellation of host waits remains open.

### HTTP/2 protocol checks

[HPACK](../src/http2/hpack.goose) uses independent encoder and decoder tables. The [header validator](../src/http2/headers.goose) checks a complete decoded block so that a stream error can leave the connection's dynamic table intact. The [frame parser](../src/http2/frame.goose) reports partial input, bytes consumed, error scope and the offsets of an unpadded fragment. The [Goose protocol tests](../src/test_http2.goose) in `scripts/test.py` cover the cases in the first ten tests in Rust's `http2_protocol.rs`, including RFC 7541 Appendix C, all 256 octets, size changes, malformed header fields, flow control, continuation order and a 40,000-byte header block split across three frames.

For a separate byte comparison, build the Rust host at `2fe6f48` with its default debug target directory.

```sh
cargo build --manifest-path "$RUST/tools/wtime-component-host/Cargo.toml" --locked --lib
python3 -B scripts/check_hpack.py "$RUST"
```

The test-only driver calls the Rust library to produce 2,048 blocks across repeated table resizes and evictions. The Goose test checks every decoded field, re-encoded byte and table size. Numeric error codes and stream scope are checked in selected cases. Diagnostic text parity is unverified.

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

```sh
cargo build --manifest-path "$RUST/tools/wtime-component-host/Cargo.toml" --locked --lib
python3 -B scripts/check_h2_client.py "$RUST"
```

[The comparison](../scripts/check_h2_client.py) runs six original tests in
Rust `6946bfe6`, then keeps their Rust servers and replaces each client
with Goose. It checks out-of-order results on 16 streams, 327,817 bytes
in each direction, bidirectional trailers, HEAD, mid-stream cancellation,
a 413 during upload, 160,000 bytes of full-duplex echo, slot reclamation
and GOAWAY refusal. Two of those servers also run with two independent
Preview 3 instances using `p3-http-api.wasm`. The two-Store tests cover
cancellation, out-of-order delivery, denied authority, timeout, response
size limits and reuse of the connection after an error.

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

Run the paired test with Python 3 and Node.js. The Rust host build needs the `wtime-run` binary as well as the library.

```sh
cargo build --manifest-path "$RUST/tools/wtime-component-host/Cargo.toml" --locked --lib --bin wtime-run
python3 -B scripts/check_h2c.py --runner build/wtime-run --oracle "$RUST/tools/wtime-component-host/target/debug/wtime-run"
```

The [independent client](../scripts/h2.mjs) sends four concurrent requests to `http-h2c.wasm` and three to `p3-h2c.wasm`, both from Rust’s `v070_integration.rs`. [The comparison](../scripts/check_h2c.py) also checks HTTP/1.1 on both ports, byte counts and responses to a disabled preface. A raw client checks SETTINGS, the connection window, a 100 response before sending DATA, two cancelled streams, 413 and 417 responses, and a graceful GOAWAY. A Preview 3 upload stays open while a second stream is cancelled after its first chunk and a third request completes. A separate pooled run uses `http-hash.wasm` to verify a 256 KiB upload, a trailer and a seven-byte response window. Both servers passed locally. The error cases use the default 16 MiB cap and an oversized declaration. The Rust embedding test uses a 32-byte cap.

The handler factory runs in each stream process. State mutated there does not propagate back to the listener. The same payload can use a separate empty final DATA frame and the timing of WINDOW_UPDATE can differ. Further work includes per-stream timeout behavior, shared embedding state, more protocol error cases and automatic request recovery after GOAWAY. The [native bundle checks](#running-trusted-native-core-modules-on-linux-x64) cover a separate Preview 3 server.

### Precompiled artifact metadata on Linux x64 and ARM64

The embedding selects the expected Store target independently of the input. ARM64 hashes the architecture name and uses `a64-neon-v1` for component fingerprints. The Linux x64 execution paths keep their existing x64 version and ISA requirements. The metadata reader never maps executable pages.

The ARM64 CI job compiles `src/test_serialized.goose` with the bootstrap toolchain and passes its ELF to `scripts/check_precompiled.py "$RUST" --arm64-reader build/serialized.elf`. On Linux x64 and under ARM64 QEMU the test reproduced all 16 files per target from Rust `6946bfe6`, rejected the opposite architecture for both core and component inputs, and ran the two byte-identical Preview 1 and 2 commands on the original Rust host. Native ARM64 Store execution inside Goose remains open in [#13](https://github.com/mewhhaha/wtime/issues/13).

For macOS and Windows the OS name precedes the architecture in the compatibility hash. The [cross-platform test](../scripts/check_store_targets.py) captures native Rust outputs and the build identity on macOS ARM64, macOS x64 and Windows x64. The Linux reader checks each file as data, including rejection for the other four targets. It never executes a transferred image. OS-specific Goose launchers and host APIs remain separate work in [#14](https://github.com/mewhhaha/wtime/issues/14).

The x64 [Store compiler](../src/aot/store_compile.goose) accepts a final
`target` argument on `store_precompile` and `store_precompile_session`.
The default is `StoreTarget.LinuxX64`. Intel macOS and Windows use the same
SysV Store callbacks and position-independent ELF image. Each gets its
own engine version. The x64 compiler refuses ARM64 targets.

The cross-platform CI job runs `scripts/check_store_targets.py --compile`
with `test_store_compile.elf` on Linux x64. On each matching native runner
`--execute` compares the original Rust host running the source, its own
image and the Goose image. It checks Preview 1 output, exit status, the
13/14 fuel boundary, epoch and Spectre profiles, and rejects other hosts'
versions. Use only trusted outputs from the same build for this step.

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

Use `scripts/check_store_targets.py --arm-compiler` with the bootstrapped
`test_arm_store.elf` to add both ARM64 targets. The
[recovery adapter](../scripts/check_arm_store.py) uses `--prepare` on
Linux x64 with WABT 1.0.42 and `--execute` with the reference host library on
ARM64. It extracts the original WAT, changes module construction to read
the fixture or its trusted image and retains the host assertions. The
short-guard case omits the x64 JNE sequence check. An additional variant
of the Unix guard test uses 2,500 i64 locals in each recursive frame.

These tests use the Rust loader, stack recovery, typed calls and callbacks.
The adapter runs 49 cases with each producer, including a nine-vector
callback, 25 mixed values across an indirect call and Store memory budget
checks with private and shared imports. Build `wtime-conformance` before
`--prepare` to encode the managed modules. The 13 additional cases in
`MANAGED` use the Rust tests' own collection limits, callbacks and
assertions. They cover reentry, minor collection, a snapshot with weak
references, tail calls with growing argument areas and recovery from
traps and allocation failure. They also check dynamic arrays initialized
from segments and snapshots of external references with weak handles.
The custom descriptor test builds its original two binaries, collects
and restores the described object, then checks the feature gate. Three
additional cases exercise segment offsets and dropped segments, collection
during indirect calls and `call_ref`, and calls through a non-final function
type. A continuation subtype resumes through its parent signature.
Two more tests cover an extended constant expression with 8,193
additions and a fixed array of 4,097 vectors. Both x64 and ARM64
size the initializer frame from live operands, with an upper bound
of 2 MiB. The ARM64 initializer probes the frame in page-sized steps.
The linked exception test uses the same
engine construction for both producers, without varying the context
restore policy. The compiler reads live memory
descriptors and delegates growth to the Store. It accepts multiple
32-bit and 64-bit funcref tables, direct and indirect calls, `call_ref`
and the three tail-call instructions. Local tail transfers reuse the
caller's operand area, with space for wider signatures. A 100,000-step
test alternates between one and 20 arguments and checks reuse after
three traps. Foreign references use the Store ABI bridge. The linked
module test checks those calls and global state on return. Constant
stack use across mutually recursive foreign instances remains unverified.
The compiler stores each passive payload once and looks up function
references through the current instance at initialization. Tests drop the
same segment twice, initialize a second instance, copy overlapping slots
and trap on a table index of 2³². A pair of linked modules exercises a shared
table, an imported start function and mutable integer and vector globals.
The snapshot test confirms that restoring an instance skips the start call
while retaining the grown imported memory. The compiler folds nested
integer arithmetic in global initializers and active data and element
offsets at the declared Wasm width. Additional tests pass a function
reference through a call, trap on null and reuse the table, and replay the
original nine-argument indirect tail-call test. A typed function reference
moves through a table and mutable global. The test checks both null
branches, the trap from a failed non-null assertion and a successful
call after the trap. The scalar exception adapter checks linked tag identity, a host
throw, host inspection of an uncaught guest payload and a second successful
call. The managed test also passes a box across the module boundary.
The numeric comparison covers all eight saturating float-to-integer
conversions plus 128-bit carry, borrow and both wide products. The
large-signature comparison sends 2,049 vectors through a guest and a host
callback, checks recovery after a host trap and verifies both halves of
every reversed vector. A second guest resumes a continuation with 4,097
arguments. Stack allocation probes each intervening page on these paths.

A larger module exercises a tail call beyond function index 8,192, a
4,096-field struct and a conditional branch over more than 1 MiB of
generated code. If a forward branch exceeds its range the compiler emits
the module again, including its stack maps and debug ranges, using the
inverse condition followed by a full-range branch. Non-final continuation
types and casts targeting an indexed continuation remain outside this
comparison.

The `debug` option on the ARM64 test compiler enables Store debug info.
The original Rust `wave2_runtime` test checks the two DWARF sections,
rejects the image with a plain engine and verifies a nested call.
During preparation, `readelf` checks that line entries and unwind records
point inside the loaded text segment on both ARM64 targets. For large
frames, X1 holds the incoming stack pointer while the prologue probes
each page. The unwind rules then switch to the frame pointer.
The tables describe guest bodies. Host trampolines have no Wasm lines.

The ARM64 atomic tests use the original `aarch64_store_cdylib_threads_atomics_and_disasm`
builder from Rust, check the six instruction families with `llvm-objdump`
and invoke the exported function before and after two traps. A second
module checks the return value and the stored bytes for every RMW width.
The compiler uses exclusive load and store pairs for updates and delegates
wait and notify to the owning Store.

#### Linux ARM64 command-line tools

Cross-compile on Linux x64 and copy the launchers and their adjacent
`.host.elf` files to Linux ARM64. The CLI uses the bounded Linux reader
and handles a closed stdout pipe. The interpreter uses the same Preview 1
directory operations as the ARM64 Store host. To compare on the target,
use native Rust reference binaries and the five guest binaries prepared
from [the Preview 1 fixtures](../tests/fixtures/native-wasi).

```sh
python3 -B scripts/build.py --backend aarch64 --target wtime-cli --target wtime-wasi --out-dir images
# On Linux ARM64
python3 -B scripts/check_cli.py reference/target/debug --build images
python3 -B scripts/check_native_wasi.py reference/tools/wtime-wasi-host/target/debug/wtime-wasi-run images/wtime-wasi images
```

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

Run `python3 -B scripts/check_arm_command.py "$RUST_WASI_RUN" build/wtime-wasi-run.host.elf`
with WABT on ARM64. For emulation on x64, add
`--qemu "$QEMU_AARCH64" --sysroot "$ARM_SYSROOT"`. Both binaries must
target Linux ARM64. The comparison checks the 13/14 fuel boundary, a
deadline in a loop, memory growth, passive segments and table growth with
and without fuel, typed function tables, 10,000 caught exceptions,
a vector payload rethrown after an indirect call, a read-only mount, stack exhaustion
and bounds traps. The last two use explicit checks in emitted code.
Under QEMU, both producers passed the deep tail chain and fuel checks.
The Rust `6946bfe6` command missed the 100 ms epoch in a self-tail call
and timed out after 45 seconds. The adapter reports this difference
after ten seconds and independently requires Goose to interrupt the call.
The Linux host provides a queue shared by wait32 and wait64. Run
`test_arm_store.elf --allow-files / -- --wait-library images/libqueue.so`
on the compiler host, then compile `tests/fixtures/aot/arm_wait.c` with
`cc -pthread -Limages -lqueue` on Linux ARM64 and add the images directory
to `LD_LIBRARY_PATH` when running the result. The driver uses two host
threads and separate Store frames to check FIFO order, timeout and reuse.

The Linux ARM64 `wtime-run` host accepts raw commands and trusted
`.cwasm` files. Build it on Linux x64 and copy both `wtime-run` and
`wtime-run.host.elf` to the target. The previous compiler builds the
private linker. Only that linker supplies the host's atomic file writes.

```sh
python3 -B scripts/build.py --backend aarch64 --target wtime-run
build/wtime-run compile tests/fixtures/precompiled/p2.wasm -o build/p2.cwasm
build/wtime-run --allow-precompiled build/p2.cwasm
```

[The comparison](../scripts/check_arm_runner.py) takes the Rust runner,
Goose host ELF and the companion image directory from
`check_store_targets.py`. It also accepts `--qemu` and `--sysroot`.
It covers default, Spectre, fuel and epoch profiles. Preview 1 exits
with code 7, Preview 2 prints a greeting and the Preview 3 fixture
checks the diagnostic for a missing run export. The latter is a negative
case. The comparison also checks trust refusal, mismatched profiles,
sixteen foreign images and the Preview 1 fuel boundary.

The loader selects its target before reading the artifact. It accepts
both the Rust file layout and Goose's compact ARM64 file layout with
64 KiB virtual gaps. Unsalted builds check the local compiler identity
and the two pinned Linux ARM64 Rust identities generated by
`tools/wtime-aot/host/build.rs` at `2fe6f48` and `6946bfe6`. The stock
Rust host rejects Goose-produced component bundles by fingerprint.
Only pass `--allow-precompiled` for trusted native code.

The Linux ARM64 runner shares the x64 listener, request worker and
disk cache implementation. Each cache key includes the target and
compiler build, and the loader checks the ELF machine before reuse.
The ARM64 Store compiler generates exception handlers and uses linked
tag IDs in the Store. The host retains exception records across calls in
64 KiB slabs. `check_arm_runner.py` exchanges three exception commands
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

Prepare the continuation inputs on x64 Linux, where `reference` is the
Rust checkout matching the CI revision.

```sh
python3 -B scripts/arm_continuations.py reference build/wtime-conformance images/continuations
python3 -B scripts/check_arm_runner.py --build-poll images/poll.elf
```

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

Run `python3 -B scripts/check_store_cache.py "$RUST_RUN" build/wtime-run`
on ARM64 Linux to exercise Preview 1 and Preview 2 command caches, fuel
profile separation, truncated files, path errors and Preview 3 HTTP/1.1
handler reuse across restarts. This includes process creation and requires
a native kernel or full system emulation. The optional TLS host passed the
[Linux ARM64 HTTPS job](https://github.com/mewhhaha/wtime/actions/runs/49922623422/job/153867653728),
including HTTP/2. Additional plaintext network cases remain open.
The wider embedding API remains incomplete.

On Linux ARM64 an embedder can enable `Store.native_signal_recovery`.
The private runner executes each native segment in a joined child with
its own signal handlers and alternate stack. The owner classifies faults
only inside a registered image. Sliced polling works with this mode.
ARM64 rejects protection keys. The child shares memory with the owner
and provides no tenant isolation.

The ARM64 job adds `--guard images/guard.elf` to the command comparison.
It runs the original Rust stack overflow guest and a 20 KiB frame variant
on both producers. With only 192 KiB committed under a 2 MiB logical
stack, each must report a single fault PC in `inner_overflow` and return
77 on the next call. This requires an ARM64 kernel. QEMU user mode alone
cannot run the joined child.

#### Linux ARM64 C embedding

On Linux x64, cross-build the public C99 library and the separate scalar
library with the same bootstrap used for the runner.

```sh
python3 -B scripts/build.py --backend aarch64 --target wtime-c-api --out-dir build/arm64
python3 -B scripts/check_c_api.py "$RUST" --prepare-arm-config build/arm64/config
```

The [private ARM64 linker](../src/c_api_arm_link.goose) exposes the 77
functions from [wtime.h](../include/wtime.h). A call saves the native ABI
registers and executes in the library's Goose context. Host callbacks can
reenter on the same thread. An epoch tick can interrupt active execution
from another thread. Each HTTP listener owns its own stacks and memories.
The public compiler cannot resolve these private pointer and thread imports.

Copy the output directory to Linux ARM64. Run from a checkout with WABT,
a C compiler, Rust 1.99 and the Rust reference in `$RUST`.

```sh
python3 -B scripts/check_c_api.py "$RUST" --library build/arm64/libwtime_c_api.so --core
python3 -B scripts/check_c_api.py "$RUST" --library build/arm64/libwtime_c_api.so \
  --config-library build/arm64/config/libwtime_c_api.so
```

The first command exchanges modules and snapshots between the two libraries.
Both the snapshot architecture tag and the module fingerprint incorporate
the target architecture. The second runs the original linked clients, live
HTTP, ownership, private configuration, scalar calls and command comparisons.
Only the private configuration test loads the library under `config/`.
Use an ARM64 kernel for the HTTP worker tests. QEMU user mode rejected
the worker clone call after starting both listeners.

#### Store metadata

The [Store metadata reader](../src/aot/serialized.goose) recognizes three generations of core module envelopes and version 1 component bundles. The Store ABI version is 5. The public cdylib interface has its own ABI version 8. The reader checks the engine version, config fingerprint, SHA-256 digest, lengths and entry boundaries. The [component check](../src/component/precompiled.goose) decodes and validates the component and compares each embedded Wasm module with its entry in depth-first order, including nested components.

```sh
cargo build --manifest-path "$RUST/tools/wtime-component-host/Cargo.toml" --locked --lib --bin wtime-run
python3 -B scripts/check_precompiled.py "$RUST"
```

[The fixtures](../tests/fixtures/precompiled/) are the uncompiled Wasm inputs from `wtime_run_compile_and_allow_precompiled_e2e_core_component_and_serve` in `v070_integration.rs` at `2fe6f48`. They use `build_wasi_p1_hello_wasm("hello-cwasm-p1\n", 7)`, `build_wasi_p2_hello_component("hello-cwasm-p2\n")` and `build_p3_http_handler_component(10)`. The [comparison](../scripts/check_precompiled.py) also constructs a component with two nested children. Rust compiles all four inputs with default settings, fuel, epoch interruption and Spectre mitigations. The Goose test uses the reference compiler build ID and target ISA mask to reproduce the headers, preserving the original native payloads. All 16 files matched byte for byte. Two constructed legacy headers normalized to version 3 and 18 format, configuration and integrity checks passed.

The metadata checks never load native code. Matching metadata does not establish that an image is trusted or that the machine can execute its instructions.

### Running trusted native core modules on Linux x64

`wtime-run` detects native artifacts by content and refuses them by default. **Use `--allow-precompiled` only with artifacts produced by a trusted compiler.** The artifact runs native instructions with the privileges of the runner. WASI permission flags do not confine that code.

```sh
RUST_RUN="$RUST/tools/wtime-component-host/target/debug/wtime-run"
"$RUST_RUN" compile tests/fixtures/precompiled/p1.wasm -o build/p1.cwasm
build/wtime-run --allow-precompiled build/p1.cwasm
# The fixture prints hello-cwasm-p1 and returns exit status 7.
"$RUST_RUN" compile tests/fixtures/precompiled/p2.wasm -o build/p2.cwasm
build/wtime-run --allow-precompiled build/p2.cwasm
"$RUST_RUN" compile tests/fixtures/precompiled/p3.wasm -o build/p3.cwasm
build/wtime-run serve --allow-precompiled --addr 127.0.0.1:8080 build/p3.cwasm
# Stop the server before running the comparisons.
python3 -B scripts/check_precompiled.py "$RUST" --bin-dir build
```

The [ELF reader](../src/aot/store_elf.goose) accepts the Store emitter's position-independent x64 layout. The [private runner](../src/aot/support/runner.goose) checks the CPU and operating system feature mask, maps the code read-only and executable, and calls `wt_store_get_desc`. The [ABI 5 reader](../src/aot/store_metadata.goose) reconstructs types, import declaration order and export signatures. The [Store host](../src/wasi/store_host.goose) links Preview 1 imports by name and type. Each [native callback](../src/aot/x64_store_host.goose) pauses the guest stack, calls the existing Goose WASI implementation and resumes the native trampoline. The public compiler does not link the private loader into guest programs.

With `--bin-dir`, the comparison also loads pristine images produced locally by the Rust reference. It checks refusal and profile errors, the original Preview 1 command, both sides of 39 fuel thresholds, start functions, memory growth, callbacks, traps and import errors. The 112 comparisons per compiler check stdout, stderr and exit status, including native entry frames. A Preview 1 command exports memory 1, grows it and reads its argument count from the second page. Edited artifacts from the metadata tests never enter this path.

### Restoring a prepared native instance

The [Goose snapshot API](../src/component/native_snapshot.goose) supports one trusted Linux x64 core image with host function imports, private memories, numeric globals and data segments. After a successful `bind_native`, call `capture_native_snapshot` on the idle instance and its Store with an empty `NativeSnapshot`. The snapshot owns copies of the memory contents and the context payload following the 256-byte ABI header. Keep it unchanged. You can release the source instance before restoring.

Use a fresh Store with the new host callbacks, map the same image with `native_modules`, then call `instantiate_native_prepared` in place of `bind_native`. It checks the SHA-256 of the native image, resolves imports again and allocates the saved extents under the destination Store’s limits. It skips the initializer and publishes the usual export handles. Release the instance and discard its Store after use or on a failed link. These local snapshots exclude imported resources other than functions, tables, managed heaps, tags, shared memory, continuations and dependent modules. The [C snapshot API](#c-linking-and-embedding) has separate wire support.

Run the [native continuation comparison](../scripts/check_native_continuations.py) to exercise [the Goose client](../src/test_prepared.goose) with both producers. The guest comes directly from Rust’s `prepared_snapshot.rs`. Its start callback changes 10 to 11. Restore leaves the new host counter at 20, and the first call returns 41 and changes the counter to 21. A second Store starting at 30 gets 51. The [growth case](../tests/fixtures/precompiled/prepared-growth.wat) also checks a mutable global, a second memory page, a dropped data segment and independence after mutation. The client checks rejection of mismatched images and repeated installation in the same Store.

### Running trusted native component bundles

By default, the Linux x64 runner accepts trusted component bundles from Rust at `2fe6f48` and `6946bfe6` with the matching CPU feature mask and from a matching Goose build. The execution profile must also match. [The build script](../scripts/build.py) computes a SHA-256 identity over the Goose compiler and runtime sources with repository-relative file names. Different entrypoints, optimization levels and checkout locations can share bundles. **Recompile old Goose component bundles** that used the earlier fixed identifier. Standalone core modules retain the existing `WTMS0003` format.

Set `WTIME_AOT_BUILD_SALT` to the same nonempty value when building both tools to restrict them to that build family. Such builds also reject unsalted Rust images inside component bundles. The salt is a compatibility setting, independent of the per-tool disk cache key. Set it at build time. For a custom Linux embedding, use `build_linux_host` from the build script. Direct `goosew` invocations outside that staging process use a separate development identifier that does not track source changes.

This compatibility check cannot authenticate a file. Use the same trust precautions as for native core modules. The [native component linker](../src/component/native.goose) maps each core image and gives each instance its own context and stack. Calls from native code to component imports pass through the existing canonical ABI. HTTP workers create fresh instances per request and release their mappings on completion.

The same comparison checks 25 Preview 2 command results, including the default, fuel and Spectre profiles, and serves the original Preview 3 handler with HTTP/2 disabled and enabled. A Node client runs three concurrent streams on a pooled server with two workers. The checks include HTTP/1.1, request echo, streamed output, a trailer, access logs and graceful shutdown.

The [command bundle comparison](../scripts/check_precompiled.py) also replays 18 Preview 2 commands from the original host capture, plus two variations with fuel checks enabled. The native host reads the return address from the paused Store stack before unwinding a failed canonical ABI callback. For the same Rust-built image, both hosts print identical diagnostics, including the native frame. Goose-generated code has its own instruction offsets. The test verifies the function identity and checks that enabling fuel moves each call site. All 20 comparisons also check the output of the raw component against the corresponding Goose image, including the exact return offsets.

The loader supports up to 65 memories with one-byte or 64 KiB pages per core instance. Each definition owns a descriptor at a stable Store address. Imports and re-exports share it, so growth respects the owner's maximum regardless of the caller's index. The loader mirrors up to 256 MiB per memory into the Goose Store at host boundaries. Copying all the memories can be expensive. A longer-term option is to let host adapters read the native mapping directly, which requires handling growth and re-entry in each adapter. Host callbacks park the active stack, including when a guest allocator runs inside an import. A core start function can call another instance and grow memory or a table before a later instance imports it.

The [native linker](../src/component/native.goose) interns recursion groups for every core image in the same engine before instantiation. It checks imports in declaration order against canonical types and current sizes. Functions can accept a subtype, mutable globals and table elements require matching types, and immutable globals can expose a wider type. Direct calls between core instances use ABI 5 function records. Managed references stay on the guest stack and can pass through shared global cells and tables.

The linker records the order of native instantiations and reserves each module's own context, tables and argument area. Cross-module calls and continuation switches use the published frame offsets. Guest stacks are 4 MiB each and shared across successive invocations. A call into a different instance while the caller waits occupies another stack. Re-entry into the same instance uses the parked stack. The linker bounds the number of stacks by potential host callbacks and the remaining component budget. If every stack is occupied a nested call can fail with `call stack exhausted`.

The [command comparison](../scripts/check_component_commands.py) appends modules to the Preview 2 output fixture. It covers an unused declaration with 24 tables, 90 empty instances, 60 instances each with a table and 60 each exporting a function. Earlier builds charged every instance the size of the largest declared module and reserved a separate stack for each. The tests execute the command after all modules have been instantiated and check its exact output and status for raw Wasm and trusted bundles from both compilers.

Each native component that uses GC gets one growable compacting heap. Its modules share the allocation cursor, current limit and type descriptors. Frames, descriptors and the usable heap share a 256 MiB budget. The separate virtual reservation includes unused alignment space for compressed references. The loader releases the heap at teardown. Exact function imports, async continuations and threads remain open.

On Linux x64, call `native_callback_backtrace(inst)` after a native component callback fails and before the next invocation. The host captures up to 64 guest frames while the caller is parked. It follows stack maps when available and checks return sites in the first 4 KiB of unmapped frames. The 256-byte component error includes only complete frames that fit. [Exception checks](../scripts/check_native_exceptions.py) cover both of Rust's callback fixtures, deep recursion, the frame limit and reuse after a trap with both compilers. The [cancellation check](../src/test_native_poll.goose) uses Rust's nested_wait fixture with both producers. The walker copies only the used tail of each suspended child stack, checks ownership and follows the saved parent return slot. After the three stacks return to the pool, the callback trace still resolves functions 3, 4 and 5 in order. A subsequent fuel interruption clears that trace and a peer can call again. This tests explicit cancellation in Goose. Rust future destruction remains a Rust-only test.

When native signal recovery is enabled, the same API retains the fault PC and caller frames until the next invocation. After the worker joins, the host searches up to 4 KiB for the first mapped caller on a bounded active stack and then walks parked segments. Stack overflow retains only the fault PC. The [Store comparison](../scripts/check_store_original.py) with hardware protection keys exercises both producers. It alternates nested three-frame faults through an exported table with single-frame faults, then resumes a parked callback and checks a successful read. These checks use a guest memory fault, while Rust's original nested interrupt test uses its interrupt page. They do not verify signal traces on separate continuation stacks.

The [linking comparison](../scripts/check_precompiled.py) checks fourteen two-module commands as raw Wasm, as complete bundles from both compilers and with one core image from each compiler in both orders. The eight GC cases cover identity, subtyping, field updates, typed calls, globals, tables, memory growth, start functions and moving collection. In [one case](../tests/fixtures/precompiled/gc-grow.wat) the provider grows a table from one to three entries before a consumer imports it with a minimum of three. The [vector command](../tests/fixtures/precompiled/vector.wat) passes mixed arguments and results across the spill boundary, reads a vector global and requires 22 fuel units. The [memory command](../tests/fixtures/precompiled/memories.wat) reverses two imported memories with different address widths, copies from a third private memory and checks growth from both modules. The [arithmetic command](../tests/fixtures/precompiled/arith.wat) uses a computed global, a data offset and a table slot. Its minimum budget fell from twelve to nine units. All fourteen commands match the Rust minimum successful fuel and fail one unit below it. The checks normalize compiler-specific native instruction addresses only when comparing different code layouts. Five more components check the exact error text, exit status and output for incompatible imports, including a function after a memory and a table before a function.

For a compiler-free embedding, use [`deserialize_trusted_bundle`](../src/wasi/store_component.goose) with an initialized Engine and a fresh `PrecompiledBundle` backed by its own `waot::ComponentBundle` arena. The handle owns a copy of the input. Pass the same Engine, the handle, a fresh `ComponentPre`, a diagnostic buffer and optional `ComponentLimits` to `from_precompiled_bundle`. Then prelink the plan and instantiate it with fresh Stores. `serialize_precompiled_component` regenerates module envelopes and the body digest while retaining the validated producer identity. Treat the handle and plan as immutable after construction.

A [separate Goose consumer](../src/test_bundle_consumer.goose) loads two modules linked through the core `math::mul` export, a variant with a custom section ending in `WTMS0002`, and four modules in three nested components. The [comparison](../scripts/check_precompiled.py) checks engine ownership, four profile mismatches, the 16-byte component limit, plan reuse errors and byte-identical serialization. It runs 35 calls per producer in fresh Stores, including three after reloading the serialized output. The `multi.wasm` and `nested.wasm` fixtures come from the Rust host’s `precompile_cwasm.rs`. The latter runs the same 24 inputs as the Rust test, sequentially. Concurrent reuse of the Goose plan remains unverified.

The comparison also checks four producers against two separately built consumers and runs [an adapted Rust receiver](../scripts/check_bundle_interop.py). To isolate the receiver test, run `python3 -B scripts/check_bundle_interop.py "$RUST" --runner build/wtime-run`. Goose verifies its own bundle and exports the component source and each native module. The compiler-disabled Rust receiver loads each module via `Module::deserialize`, checks that its serialization is unchanged, and creates a local bundle with `PrecompiledBundle::serialize`. All seven adapted tests passed, including a real Preview 2 guest and six threads sharing a Rust prelinked plan. The two direct Rust bundle-consumer failures [remain in the original suite](#original-wtime-run-cli-tests).

### Compiling Store images on Linux x64

`wtime-run compile` uses the [Goose Store emitter](../src/aot/store_compile.goose) to generate position-independent x64 code. It takes raw Wasm, validates it and writes the artifact atomically. Core images use the `WTMS0003` envelope and a source SHA-256 digest. The [bundle writer](../src/component/compile.goose) compiles the modules of a component in depth-first order. Goose uses a distinct producer identity for bundles, so a Rust-only component consumer will reject that fingerprint. Core modules can be exchanged in either direction.

```sh
build/wtime-run compile --fuel tests/fixtures/precompiled/p1.wasm -o build/hello.cwasm
build/wtime-run --allow-precompiled --fuel 14 build/hello.cwasm
# Expect hello-cwasm-p1 and exit status 7.
build/wtime-run compile tests/fixtures/precompiled/p2.wasm --output=build/command.cwasm
build/wtime-run --allow-precompiled build/command.cwasm
```

The [Store call adapters](../src/aot/store_calls.goose) translate between Store ABI 5 and the internal operand stack. They pass raw scalar and vector bits in registers and a spill area, dispatch host imports, and return trap status to the embedding. The compiler shares the interpreter’s block fuel estimates. The compiler checks separate limits of 16 million entries for the type section and for the combined signatures of imported and defined functions. Large call adapters check the stack before writing spills. A linked instance reserves enough space for a tail call by the widest peer in the instantiation plan. Calls from the component host through a flat buffer can use up to 64 KiB for arguments and results together. Native peers pass values directly and can exceed this buffer size.

The [precompiled comparison](../scripts/check_precompiled.py) checks 11 widths from 64 through 8,192 parameters and the same number of results in both core and linked commands. Before the change Goose produced two of the 22 images. Both compilers now pass all 22 with their own hosts. The opposite host also runs the core images, and Goose runs the Rust bundles. A narrow caller additionally checks all 513 arguments to an indirect tail call in a peer. Both compilers reject a module whose 1,001 imports expand to 16,016,000 parameters with identical diagnostics. The [C comparison](../scripts/check_native_scalars.py) also calls reversing exports at six widths through 8,192. All 40 additional actions pass for each pairing of producer and C host. Exact function imports, other memory layouts and wider suspended callbacks still need work or verification.

The native initializer evaluates up to 4,096 instructions per constant expression. It handles wrapping i32 and i64 addition, subtraction and multiplication in globals, nested constructors and active segment offsets. Data segments check for overflow when adding the length. Table segments check the starting offset first, then compare the item count with the remaining space. [The comparison](../scripts/check_precompiled.py) runs seven examples and two overflow traps with both producers on both hosts.

The [segment offset comparison](../scripts/check_precompiled.py) varies the two-module arithmetic command. When compiling components on Linux x64 the Store compiler follows immutable global initializers in declaration order. It rejects active offsets that depend on an imported global, checking elements before data. Core embeddings still resolve valid offsets during initialization. Applying this check to all embeddings previously blocked five valid modules in the locked multi-memory scripts. The Goose C API again compiles all 120 valid modules. Before the change Goose accepted all five negative cases. All six variants now match Rust for raw input, cache, Spectre and explicit compilation, including diagnostics and preservation of an existing output file. The positive case computes a table offset of four through a defined global and runs the resulting bundle.

One execution difference remains. In [arith.wat](../tests/fixtures/precompiled/arith.wat), change the initializer of `$at` to `(i32.add (global.get $base) (i32.const 1))` and leave both segment offsets unchanged. The imported value is five. Goose computes six and returns success. Rust `2fe6f48` returns status 1 for both the raw command and its own bundle. Changing the comparison to expect zero makes the Rust command succeed. Adding an unused `(type (struct))` to the command module instead makes both engines produce six. Rust emits dynamic global initializers inside the `module.uses_gc` condition in `tools/wtime-aot/src/x64/store_rt.rs`. Goose evaluates these initializers regardless of GC use.

The [native table emitter](../src/aot/store_tables.goose) supports active segments with constant offsets, passive function segments, `call_indirect`, get, set, size, growth, fill, copy, initialization and element drop. A passive segment stores function indices in the image. Each Store resolves them to its own ABI 5 function references and keeps a separate drop flag per segment. Copy checks both ranges before writing and handles overlapping spans even when imports alias. The scalar subset also supports `externref` tables containing nulls. Each frame reserves capacity in advance, up to 131,072 slots per growing table or its larger initial size. The host limits total reserved capacity to ten million slots per frame. For [native array modules](#native-scalar-instructions-on-linux-x64), passive elements live in a per-instance buffer initialized once. The C interface supports [snapshotting tables of function and continuation references](#c-linking-and-embedding). Host payloads for non-null external references remain open.

[Cross-compiler checks](../scripts/check_precompiled.py) exercise null, signature and bounds traps, an empty segment past the table end, argument spills, and growth on both sides of the limit. The [shared table fixture](../tests/fixtures/precompiled/shared.wat) has different local type indices in the caller and callee. The callee updates a global and grows memory while the caller owns no memory. The test runs both raw guests and both producers’ bundles on Goose, plus the Rust bundle on Rust.

Compile with `--epoch` or `--epoch-ms [N]` and run with `--allow-precompiled --epoch-ms N`. The optional compile-time value selects the profile. The run-time value sets the deadline. The comparison builds Preview 2 bundles with four flag forms on both compilers, checks that the Goose runner rejects the wrong profile, and tests both native core producers on both hosts. A nonterminating loop reports the same interruption and entry frame on both. The deadline watcher runs in the command process and signals a word shared by all native Store frames. Guest code checks it on function entry and loop iteration. Blocking host calls can delay interruption.

For native Linux x64 core commands, an epoch deadline does not notify a parked atomic wait. Supply a finite Wasm timeout or arrange for another worker to notify the address. An indefinite wait can block beyond `--epoch-ms`. The Store's explicit interrupt still wakes parked workers.

Previously, a 200 ms wait with `--epoch-ms 90` returned 0 at the epoch deadline with no notification. The [command host](../src/wasi/store_host.goose) now keeps the wait callback's interrupt pointer separate from the epoch timer. The wait returned 2 on both hosts for an imported memory in a child, an imported memory in the parent and a defined memory. The [thread comparison](../scripts/check_wasi_threads.py) repeats these checks with 300 ms waits and a 150 ms deadline. It also checks a real notification after the deadline and interruption of a busy child.

With `--spectre`, the x64 Store compiler emits `lfence` after memory bounds checks on the supported loads, stores, copies, fills and active data segments. On raw Wasm the runner compiles an image in memory, then executes it. Existing images still require `--allow-precompiled`. The tests check profile compatibility, fence emission and execution on a small fixture. They make no claim of complete mitigation coverage.

With `--bin-dir`, [the comparison](../scripts/check_precompiled.py) also runs Goose-generated core images under both CLIs, including all 39 fuel boundaries. It builds the original `v070_integration.rs` with `CARGO_BIN_EXE_wtime-run` pointing to the Goose launcher. The selected test compiles all three fixtures, checks trust errors and runs the two commands and the HTTP server. The Rust host library and its dependencies are required for this test only.

### Native Store cache on Linux x64

Use a dedicated directory that you control. The cache contains executable code and the host sets the directory permissions to `0700`. Keep it separate from guest preopens. Only use cache contents from a trusted source. Content digests detect corruption but do not authenticate the producer.

```sh
build/wtime-run compile --cache-dir build/native-cache tests/fixtures/precompiled/p2.wasm -o build/command.cwasm
build/wtime-run --cache-dir build/native-cache tests/fixtures/precompiled/p2.wasm
build/wtime-run serve --cache-dir build/native-cache --addr 127.0.0.1:8080 tests/fixtures/precompiled/p3.wasm
# Stop the server before running the comparisons.
python3 -B scripts/check_store_cache.py "$RUST_RUN" build/wtime-run --rust-checkout "$RUST" \
  --library "$RUST/tools/wtime-c-api/target/debug/libwtime_c_api.so" --library build/libwtime_c_api.so
```

With `--cache-dir`, compiling, running or serving raw Wasm uses the native Store compiler and its [current restrictions](#compiling-store-images-on-linux-x64). Passing a separate precompiled file still requires `--allow-precompiled`. In C, call `wtime_config_artifact_cache_dir` before creating the engine. Each core module, including a module embedded in a component, gets its own [cache entry](../src/wasi/store_cache.goose). The key includes the source, compiler profile, Goose sources, compiler binary digest, optimization level and host entrypoint. The CLI, C library and Rust reference therefore use different keys. The loader checks the `WTAOTC01` header, length, SHA-256, ABI, configuration, source identity and ELF layout. It accepts files up to 512 MiB. A miss or invalid entry triggers compilation. The host publishes the replacement read-only by atomic rename.

The [comparison](../scripts/check_store_cache.py) checks Preview 1 and 2 output, stable cache entries across compilation and execution, separate fuel settings, recovery from truncation, path diagnostics, a Preview 3 HTTP restart and reuse across C engines. After building the original Rust `artifact_cache` test, pass `--rust-checkout` to compile its own Wasm generator against the reference `wat` library. The [C client](../tests/fixtures/c-api/cache.c) runs the resulting 48-helper guest twice and the 16-helper guest with eight callers sharing an engine, then with eight fresh engines. Both waves check results and the single published file. Goose serializes C calls. These checks cover correctness and reuse. They omit the Rust test’s timing assertion, Rust-only engine options and PGO configurations. Linux cache paths currently reject `..` components. Windows and macOS caches remain unverified.

### Component composition

Use `--plug [IMPORT=]PATH` repeatedly with `wtime-run`, `serve`, `compose` or `compile`. Supply each consumer before its dependencies. The [composer](../src/component/compose.goose) matches the import sort and name, preferring exact names and then compatible interface versions. It embeds the original components in dependency order, shares unresolved imports, [remaps their types](../src/component/compose_types.goose) and re-exports the socket’s exports. It validates the wrapper before publishing it. The CLI currently limits the aggregate inputs to 64 MiB. The Goose library supports named graphs through `add_named_component`, `set_root`, `wire`, `plug` and `chain_interface`. Call `compose_plan` for the ordered component names and wrapper, or `compose_bytes` for just the wrapper. Dependency ties follow registration order. Validation checks even disconnected cycles before pruning unreachable nodes. The composition client also exercises renamed ports, missing exports, duplicate names, an unknown root, self-links and recovery after an invalid edge.

```sh
fixtures=tests/fixtures/precompiled
build/wtime-run --plug "$fixtures/plug.wasm" "$fixtures/socket.wasm"
build/wtime-run compose --plug="demo:math/ops@0.1.0=$fixtures/plug.wasm" "$fixtures/socket.wasm" -o build/composed.wasm
build/wtime-run build/composed.wasm
python3 -B scripts/check_compose.py --oracle "$RUST_RUN"
python3 -B scripts/check_run_original.py "$RUST" --suite component_composition
```

The two inputs come from `cli_wtime_run_plug_compose_and_compile_end_to_end` in the Rust host’s `component_composition.rs`. The original test also runs the composed component with the Rust host and checks the result of the exported command. The [wrapper comparison](../scripts/check_compose.py) checks status, diagnostics, output bytes and preservation of the old destination on failure. Pass `--records DIR` to include additional host inputs captured by [the component recorder](../scripts/check_component.py). Across 183 distinct valid library and host inputs, 181 wrappers matched byte for byte. Both tools rejected two cases with identical diagnostics for a concrete resource and a nesting limit.

### Original wtime-run CLI tests

[The launcher check](../scripts/check_run_original.py) inventories the original Rust tests that use Cargo’s `wtime-run` executable, then builds those sources unchanged with the selected launcher. It fails on unexpected inventory, failed or skipped cases. Run it from this checkout with a Rust reference built as above and the reference toolchain’s `wasm32-wasip2` target installed.

```sh
python3 -B scripts/check_run_original.py "$RUST" --runner "$RUST_RUN"
python3 -B scripts/check_run_original.py "$RUST" --runner build/wtime-run
```

On Linux x64 at Rust revision `6946bfe6`, the original Rust runner passes 9/9.
The unmodified Rust receiver accepts only its own compiler fingerprint. Running the same
suite with Goose therefore reports 7/9, with both failures in `precompile_cwasm`.
Both tests get through compilation before the separate consumer rejects the bundle.
Keep this comparison as a control when testing compatibility.

#### Reading trusted Rust bundles with Goose

For each platform the unsalted reader pins the package version and
compiler ID together for the original Rust v0.15.0 release, its
`6946bfe6` successor and the final Rust v0.16.0 build. The host build
script computes these IDs from source and target information. A
trusted artifact must also match the engine profile and CPU. The
Goose writer retains its own identity and its original ABI 5 version
field. Cache reads continue to require the local compiler identity.

Run `python3 -B scripts/check_store_producers.py "$RUST_RUN" build/wtime-run`
with each trusted Rust executable. For each producer this runs all
four matching configurations, rejects the other twelve combinations
and rejects four altered fingerprints.

#### Reading Goose bundles in an existing Rust host

Use [the optional reader patch](../tools/compat/goose-reader.patch) in a separate
Rust v0.15.0 or v0.16.0 checkout when migrating a trusted application. It adds a second, explicit
compiler identity to the Rust component bundle reader on Linux x64. The patch leaves
the Rust writer, disk cache keys and Goose output unchanged. Both builds must be unsalted.
In the exact Goose checkout used to build the producer, run the following with
`RUST` pointing to the clean Rust checkout.

```sh
git -C "$RUST" apply "$PWD/tools/compat/goose-reader.patch"
WTIME_GOOSE_BUNDLE_ID="$(python3 -B scripts/build.py --print-bundle-id)" \
  cargo build --locked --manifest-path "$RUST/tools/wtime-component-host/Cargo.toml" --bin wtime-run
```

Rebuild the consuming application with the same environment setting whenever the trusted
producer ID changes. Omitting the variable at build time restores Rust-only acceptance.
A matching fingerprint indicates compatibility. It cannot authenticate executable code.
Load only trusted native artifacts and never derive the pin from a supplied bundle.

Run `python3 -B scripts/check_rust_receiver.py "$RUST"` against a Git checkout of
the reference. The check applies the patch to an archive of HEAD in a temporary directory.
It compares absent, incorrect and correct pins across default, fuel, epoch and Spectre
configurations, checks changed fingerprints and runs all nine original tests with the
correct pin. The pinned run passes 9/9 with zero filtered tests. A final build with the
correct pin and a nonempty `WTIME_AOT_BUILD_SALT` must fail with the unsalted-build diagnostic.

#### Staging release archives

Build the default tools and a separate host with `--system-tls` first. Use
the version reported by the built tools for the staging tag. Linux x64
requires `qemu-x86_64` with `openat2` support (CI uses 10.0.13).
The checker runs the packaged runner, CLI, binding generator and compiler
on Nehalem (x86-64-v2), then compiles and runs a minimal module there.
The baseline covers the TLS runner shipped in Docker. Guest compilation
still defaults to the current host CPU. For Linux x64 run

```sh
python3 -B scripts/build.py --target wtime-run --system-tls --out-dir build/tls
python3 -B scripts/package_release.py --target x86_64-unknown-linux-gnu --tag v0.17.4 --tls-dir build/tls
python3 -B scripts/check_release_archives.py --target x86_64-unknown-linux-gnu --tag v0.17.4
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
tag build can publish the GitHub release and the two Linux images.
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

```sh
python3 -B scripts/check_scriptw.py --scriptw "$SCRIPTW" --oracle "$RUST_AOT" \
  --corpus "$SCRIPTW_REPO/target/peers/fast"
```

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

```sh
python3 -B scripts/check_scriptw.py --compiler-wasm "$SCRIPTW_DIR/build/scriptw-compiler.wasm" \
  --oracle "$RUST_AOT" --build dist/bin --corpus "$SCRIPTW_DIR/target/peers/fast"
```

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

For the linked Scriptw path, use a trusted stock Scriptw release executable and a checkout
containing the revision in its `compiler-identity` output.

```sh
python3 -B scripts/check_scriptw_linked.py "$SCRIPTW_REPO" --scriptw "$SCRIPTW"
```

The [test adapter](../tests/fixtures/scriptw/compiler.patch.in) builds a private archive
of Scriptw and leaves the checkout and installed binaries untouched. Scriptw provides the
JS frontend, linker and host imports. At the two module compilation sites, the adapter
loads fresh native x64 images built by the Goose Store compiler. Its version string includes
both compiler identities. The driver requires both ELF files, both load confirmations,
a successful exit and identical output. Use `--extra /path/to/trusted.js` for additional
deterministic programs. The test compiler reserves 1,048,576 virtual Wasm pages so the
large linked runtime fits the Goose data region.

On Scriptw `feba3add9`, the [mixed-feature test](../tests/fixtures/scriptw/linked.js)
returned `92|1267650600228229401496703205418|1,234,567`. Separate array and mixed-feature
programs returned `6820` and `torture completed`. The direct Scriptw WASI emitter can
still reject programs that need `scriptw_host.number_pow` before passing any Wasm to wtime.
This adapter does not change Scriptw's installed compiler or test all dynamically compiled code.

`custom_module_version` accepts UTF-8 strings up to 255 bytes. The Store test exercises
a Rust consumer with compilation disabled, including empty and 255-byte custom versions
and mismatches against default, omitted and other custom versions.

#### Runner command line

[The argument comparison](../scripts/check_run_args.py) extracts 36 literal negative cases
from the original parser tests. Run `python3 -B scripts/check_run_args.py "$RUST" --strict-usage`
to compare complete help, exit codes, stdout and stderr. All 36 match in full, up from zero
with the shorter usage appendix. CI runs the strict check. The [text](../src/cli/run.txt)
reproduces Rust's descriptions of other platforms and optional features. Consult the
[Goose support notes](../README.md) for the actual host capabilities. The 17 certificate
cases check parsing and errors on a build without TLS transport.

The runner reserves only `serve`, `compile` and `compose` as subcommands. To run a module, pass its path directly. The Goose inspection commands moved to [wtime-component](../src/wtime_component.goose). All 18 initial comparisons for files named `run`, `check` or `inspect` differed on the previous runner. All 24 now match, including missing files, literal `--` and `--version` in guest arguments.

The Linux comparison also exercises Rust’s `parses_non_utf8_unix_paths_without_panicking` cases through the CLI. Before the fix, 62 of 65 Unix path and argument cases differed. All 65 now match including the usage appendix. Filesystem operations use the original bytes. Diagnostics and the program name passed to the guest replace invalid sequences with U+FFFD. A Preview 1 guest writes its argument buffer to stdout so the comparison checks the actual bytes. Numeric options and import names require valid UTF-8. An existing filename containing `=` still takes precedence over a plug import override.

The same script compares 598 option combinations across the four commands. Before the mount changes, 92 differed because Goose opened directories while reading the options. One more differed on a missing `--addr` value. All 598 now match on status, stdout and the complete stderr. Another 38 checks cover error order, flags after the server input, invalid UTF-8, and directory mounts. The command checks its input format and trust before opening mounts. The server opens mounts before checking the component. On Linux a host path can contain arbitrary non-NUL bytes when the guest name after `::` is valid UTF-8.

The comparison uses the default Rust host with its optional TLS feature disabled. All 17 certificate path cases match, including repeated CA inputs, unreadable files, trusted bundles, and errors before the guest starts. Core commands ignore CA files. Component commands read them after compilation or deserialization. Servers read them before the certificate and key. For readable server credentials the runner reproduces the default Rust diagnostic about `--features tls`. These checks cover CLI file handling only. See [optional system TLS](#optional-system-tls-on-linux) for encrypted transport.

The same comparison runs 42 additional input cases on Linux. Before sharing the CLI reader, 31 of the first 36 differed, including missing files, non-directory parents, symlink loops, long names and invalid composition inputs. The six other cases check regular files, symlinks, pipes, parent components and empty input. All 42 match status and both output streams. The private x64 runner takes explicit filesystem grants from the launcher. Only the standalone CLI takes bare guest arguments.

The comparison also checks `compile` and `compose` output on Linux x64. All 22 path errors and both partial writes match Rust in exit status, stdout and stderr. A one-byte file size limit forces each partial write in a child process. The test checks for leftover temporary files, verifies that failed writes and invalid inputs preserve the destination, and holds the old file open across a successful replacement. The Linux runner distinguishes failures during creation, writing and commit. The direct bootstrap executable and other hosts still return a generic write error.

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
`python3 -B scripts/check_shutdown.py reference --desktop images`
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

The dispatcher starts and joins a Linux worker per callback. The worker has a separate Goose Store and stack. This costs a thread launch but allows the dispatcher to keep delivering notifications if a callback fails an assertion. The runtime still prints its diagnostic. `shutdown_callback_error` returns the last nonzero result, including -1 for abnormal worker termination or a negative allocation or launch error. This isolates an assertion without implementing Rust stack unwinding.

Drop each listener with `shutdown_drop`. Stop other users of the hub before calling `shutdown_close` on the opening thread. It joins the worker and restores each saved disposition only if the corresponding handler is still installed. Teardown unpublishes the eventfd and waits for in-flight writes before closing it. Coordinate other handler changes with installation and teardown because checking and replacing a Linux disposition takes two system calls.

Run `python3 -B scripts/check_shutdown.py "$RUST"`. All four original Rust tests passed. The [Goose test](../src/test_shutdown.goose) covers the four behaviors with a Goose assertion in place of a Rust panic and Linux `tgkill` for the thread-directed delivery exercised by Rust's `raise`. The previous signalfd worker missed a SIGTERM directed at the owner. The new implementation passed 20 consecutive local runs alternating process and thread delivery, inherited blocked SIGINT and ignored SIGTERM. Each run checked repeated triggers, one assertion diagnostic, a later callback returning an error, a reentrant callback, a fresh listener on the next signal, reinstall and cleanup. An independent test embedding installed its own SIGTERM function after opening the hub, verified its exact address after closing and received SIGTERM successfully.

### Linux socket reactor

The [reactor](../src/wasi/reactor.goose) supports Linux x64 hosts linked with memory views. Import `wasi.reactor` and call `wwasi::reactor_new()`. Check the returned status before using the handle. Pass a descriptor, a 64-bit token and an interest mask to `reactor_register`. TCP streams, listeners, UDP sockets and other pollable descriptors use the same API. All ones is reserved for wakeups. Change the mask or token with `reactor_reregister`. Empty interest disarms a watch while keeping the registration. Use `reactor_deregister` before closing a descriptor or `reactor_deregister_token` to remove every watch with a given token, even after the original descriptor closed.

`reactor_poll` clears the event list and returns its new length or a negative Linux error number. Timeouts use nanoseconds. Zero checks immediately and a negative timeout waits indefinitely. A waker obtained with `reactor_waker` can interrupt that wait from another worker. Repeated wakes coalesce. Each owner must retain its handle until its calls return. Use `reactor_clone` or `waker_clone` for independent ownership and pair each owned handle with `reactor_close` or `waker_close`. Wakers become inert when the last reactor closes.

Run `python3 -B scripts/check_reactor.py "$RUST"` to compare against `tools/wtime-wasi-host/tests/reactor.rs`. All 14 original Rust tests and all 14 [Goose counterparts](../src/test_reactor.goose) passed on Linux x64, including 64 concurrent TCP echoes of 4,096 bytes each. A separate 513-entry poll test reproduced a 200 ms delay at slots 256 and 512. After passing the complete checked slice to a single poll call, slots 0, 255, 256 and 512 each took less than 1 ms locally. Four additional library cases passed on both hosts. They cover interest masks, reserved tokens, timeout rounding and saturation, and reassigning one of two descriptors that share a token. The Goose test uses live TCP sockets to verify that removing the old token preserves the reassigned descriptor. The HTTP coordinator can now wait for any child without a periodic timeout. The Linux reactor uses epoll and eventfd.

### Desktop socket reactor

The [desktop backend](../src/wasi/tool/reactor_io.goose) uses the same
registration table and 64-bit tokens as Linux. It takes a snapshot of the
armed sockets, duplicates each socket for the duration of a poll, and
discards events for generations that have since been replaced. A private
socket pair interrupts `poll` on Mac and `WSAPoll` on Windows. Registry
changes rebuild the snapshot. An explicit wake returns control to the caller.
The duplicate handles add per-poll work and count against OS limits.

Add `--target wtime-reactor` to the desktop network test build. After
linking the Mac objects, run
`python -B scripts/check_reactor.py RUST_CHECKOUT --desktop TOOLS`.
Use `--wine` when testing a Windows build on Linux. The driver starts
64 concurrent echo clients and checks all 4,096 bytes per connection.
For the cross-thread case, build a private test library with
`python3 -B scripts/check_reactor_threads.py TOOLS --build windows`
(or `macos` or `macos_arm`). On Mac run the same link step on
`TOOLS/reactor-threads` as on `TOOLS`. Add `--threads` to the native
desktop check. Two host threads enter separate Goose instances because
each embedding library serializes its calls. They share only the native
reactor registry and handles. The test wakes both timed and indefinite
polls and checks that waking after close succeeds. The test exports stay
out of the public library. The raw descriptor test uses Winsock sockets
on Windows, where Rust only runs that case on Unix.

### WASI threads in core commands

The [ID allocator](../src/wasi/thread_ids.goose) wraps at 536870911 and skips IDs still in use. The embedding and cooperative scheduler check existing worker slots. The native command keeps an array of live IDs shared by parent and child Stores. It grows with concurrent spawns and releases IDs after a failed start or worker completion.

Run `cargo test --locked --manifest-path "$RUST/tools/wtime-wasi-host/Cargo.toml" --lib threads::tests::` and the guest comparison below. With ID 1 still live, the Goose embedding previously returned -1 after issuing 536870911. It now issues 2, matching Rust. The guest recorded all three IDs in shared memory. The cooperative scheduler produced the same sequence. The native command allocator also passed the Rust test's three-ID exhaustion and reuse sequence and retained live IDs while growing its table.

On Linux x64, `wtime-run` detects `wasi.thread-spawn` and checks the signature of `wasi_thread_start`. Use `--max-threads N` to change the default limit of 64 live children. Spawns beyond the limit return -1. Raw, cached and explicitly trusted precompiled commands use the same [native worker implementation](../src/wasi/command_threads.goose). Each child starts a separate Store with its own globals and fuel. Children share the imported memory mappings, atomic wait queue and Preview 1 descriptor table. A child can close or move a descriptor opened by its parent and vice versa.

A spawn waits for the child's start section to finish. A failed initialization returns -1 to the caller. A normal return joins descendants. A running worker's trap or `proc_exit` terminates the CLI process, including any blocked siblings. The [cooperative scheduler](../src/wasi/threads.goose) remains available for source commands without native worker support. It uses [parked stacks](../src/runtime/workers.goose) in one Store, so blocking host calls can delay all workers. The cooperative path retains completed instances and cannot spawn workers in start sections.

```sh
cargo test --locked --manifest-path "$RUST/tools/wtime-wasi-host/Cargo.toml" --test wasi_threads
python3 -B scripts/check_wasi_threads.py --oracle "$RUST_RUN" --images
python3 -B scripts/check_wasi_threads_original.py "$RUST" --oracle "$RUST_RUN"
python3 -B scripts/check_run_original.py "$RUST" --suite v070_production_server
```

The [command comparison](../scripts/check_wasi_threads.py) runs 34 raw and 68 precompiled cases on each host, using both compilers. It also checks two executions with the same cache directory. For source and each image producer, the parent blocks reading a pipe while the test checks for at least three tasks in `/proc`, supplies one byte and verifies successful completion. The cases include growth in both directions, separate shared imports, nested spawns, failed child initialization, slot reuse, exit, traps and timeouts. All four close and renumber comparisons initially failed with a copied descriptor table and pass with shared updates.

All 13 Rust `wasi_threads.rs` tests passed on Rust `2fe6f48`. The [guest comparison](../scripts/check_wasi_threads_original.py) extracts Wasm text from 12 of them, adds a command entry and checks the shared results in the guest. Fifteen cases passed with source and both images on each host. These include four workers performing 40,000 increments, a producer and consumer, an open/read/close across workers and a trap with waiting and spinning siblings. The production server test also checks Preview 3 dispatch and shutdown on SIGTERM.

The [Goose embedding test](../src/test_wasi_joins.goose) ran 18 cases with unchanged guest code from all 13 tests. This includes both invalid entrypoints, an initializer rejecting the first spawn, two rejected starts, recovery under the child limit, isolated memory bindings and a child reading and closing a descriptor opened by the parent. The workers each invoked join through a child handle and the owner handle. Both returned before the parent released the workers, while two independent host joiners waited for both workers to finish. Each of the simultaneous join, trap, exit 0, exit 42 and low fuel scenarios passed 20 consecutive local runs.

The three fuel cases use the original budgets. A child granted 100,000 units completed 50 increments. A child granted 10 units reported one out-of-fuel error with the assigned thread ID. A Store initializer setting 100,000 units allowed 75 increments. The trap and exit tests check that the host survives, the group reports the initiating thread, both parked and spinning siblings stop and subsequent spawns fail. The Rust host tests still include assertions outside this coverage, particularly failure to create a pooled Store and Rust reference counts. The Goose embedding uses scoped handles and the Linux launcher's worker stack size.

Native addresses in parent backtraces vary by compiler. The current implementation copies the image at startup and serializes the descriptor table on file operations. A shared native table could avoid that work but would require a new lifetime and locking protocol across Stores.

#### Joining shared-memory workers from a Goose host

The Linux x64 [thread group](../src/wasi/thread_group.goose) uses the [memory view API](../src/runtime/memory_views.goose) with one or two shared memories. Build with the native memory view imports. Inside a view Store, call `with_wasi_threads` with the shared memory and a `WasiThreadsConfig`. The library defaults to 16 live children. Set `second` for another shared memory, or `has_child_fuel` and `child_fuel` for an independent budget per Store. The callback receives a borrowed `WasiThreadsCtx`. Keep all uses of it in this scope and join any additional host observers before returning. Scope exit joins outstanding children before releasing the registry. The registry reserves 400 bytes plus 32 bytes per slot, up to 4 GiB of virtual address space.

Call `dispatch_wasi_thread` before ordinary memory worker dispatch at process entry. Its callback receives the child context, thread ID and argument. Use `init_thread_store`, import the shared memory slots and link the guest. The [host adapter](../src/wasi/thread_host.goose) checks the selected module’s entrypoint in `register_wasi_threads` and routes spawn and Preview 1 calls through `dispatch_thread_host`. Call `thread_ready` after successful instantiation and before invoking `wasi_thread_start`. Returning before that acknowledgement rejects the spawn. The library counts successful spawns separately from live or starting children.

For a shared Preview 1 table, use `with_thread_files` with the owner’s `Preview1Files`. Install preopens before entering the scope and keep the owner and its names stable. Each dispatcher can use its own scratch table. Only close the owner's descriptors after scope exit. See the [embedding example](../src/test_wasi_joins.goose).

The first terminating event sets a shared word that the interpreter checks at execution boundaries and during atomic waits. An owner calling `join_all_threads` waits for all workers and receives the recorded error count. A worker calling it returns the current count immediately. `recorded_error(ctx,0)` returns the initiating failure, including up to 256 bytes of message. `take_termination` reports the reason once. A clean exit records no error. A Store can acknowledge cancellation with `store_reset_cancellation` and re-enter the guest, while the terminated group continues to reject new spawns.

## Binding generator

The CLI emits Rust host code by default. Use `--lang goose` for Goose interface declarations. The generator runs entirely in Goose. The emitted Rust code targets the Rust component host API and includes sync and async callbacks, linker registration, typed handles for eligible exports, and dynamic calls. Host conversions cover records, variants, enums, flags, tuples, lists, options, results, resources and async handles. The WIT reader resolves aliases, inline interfaces, resource declarations and dependencies in a package directory.

Goose programs can import [bindgen.api](../src/bindgen/api.goose) to generate Rust from source text, a parsed `WitDoc` or a path. The path API fills a `WitPaths` output with the sorted files actually read, including dependency directories up to 16 levels below `deps`. Use `wcomp::wit_path_at(paths, i)` to read a path. On failure the generator clears the output and paths and writes the diagnostic to the error buffer. The API tests exercise repeated calls, including a failed call between successful calls, and verify ordering across nested directories. Sibling files inherit their directory's package even when the declaration is in a later file. The loader keeps independent packages in flat dependency files, detects conflicting headers and reports both filenames for duplicate interface and world names. The resolver processes interface uses and world includes in dependency order, resolves top-level aliases and checks rename collisions. When no exact interface or world is available, the resolver selects the highest compatible version. An explicitly versioned import retains the requested linker key. An unversioned WIT path can select the highest available version.

The [WIT comparison](../scripts/check_wit_fixtures.py) extracts 19 inputs from all ten tests in Rust’s `tools/wtime-component/src/wit.rs` and eight more from four component integration tests. The CLIs initially agreed on 6/19 library inputs. When the integration tests were added they agreed on 21/27 overall. All 27 now match on exit status, stdout and stderr. This covers complete generated bindings, dependency resolution, WASI annotations, nested comments, malformed signatures and rejection of borrowed handles inside future and stream payloads. The external context case supplies the other package through a dependency directory. The comparison exercises the CLI and does not check every field of the Rust parser’s returned document.

Use `--guest` for Rust wasm32 imports, export traits, Canonical ABI shims and cleanup functions. The embedded Rust runtime template is output text for the guest. The generator computes aligned record fields, discriminants and indirect results. Functions with more than 16 flat parameters pass an aligned argument buffer. Imported calls track temporary allocations. Exported results keep their buffers until the post-return call. A resource wrapper owns a handle until drop or transfer. The borrowed view carries a lifetime and has no destructor.

Build the Rust oracle and, optionally, the reference component host library in a checkout at `2fe6f48`. Run the following from the Goose tree.

```sh
cargo build --locked --manifest-path "$RUST/tools/wtime-bindgen/Cargo.toml"
cargo build --locked --manifest-path "$RUST/tools/wtime-component-host/Cargo.toml"
python3 -B scripts/check_bindgen.py --oracle "$RUST/tools/wtime-bindgen/target/debug/wtime-bindgen" \
  --guest-execution --component-host "$RUST/tools/wtime-component-host/target/debug/libwtime_component_host.rlib"
```

The [comparison](../scripts/check_bindgen.py) initially matched 0/27 invocations. All 155 now match stdout, stderr, output files and exit status, including reserved identifiers, collisions and async imports. With Node and the Rust target `wasm32-unknown-unknown` installed, `--guest-execution` compiles a guest, runs it with a host import and checks UTF-8 data, record alignment, both option variants and post-return calls across repeated invocations. The optional library argument also checks generated Rust with the 2024 edition and warnings denied. The [identifier tests](../src/test_bindgen.goose) port the Rust unit test. The original CLI integration test passed when recompiled with `CARGO_BIN_EXE_wtime-bindgen` set to the Goose launcher.

Run `python3 -B scripts/check_bindgen_original.py "$RUST"` with
`wasm32-unknown-unknown` installed. Against Rust `6946bfe6`, the original
13 integration tests passed on Rust and then on the Goose results. The
adapter compares generated bytes, source paths and diagnostics before
returning the Goose source to each test. The tests use the Goose CLI for
subprocesses. Rust retains the typed error after an exact diagnostic match.
For the parsed document test the adapter sends the original WIT to Goose
for parsing. This does not exercise Rust object identity across a language
boundary. The shared Goose API now trims Unicode whitespace in host module
prefixes, including on direct calls. Guest generation ignores this option.

Add `--serde` to the comparison command above to build a temporary Rust
consumer with Serde and serde_json. The test checks the JSON representation
of a nested variant containing a list of records, including a non-ASCII key
and the minimum signed 64-bit value. It also checks the empty case and a
malformed record. These are dependencies of the test consumer only.

CI also runs the [Rust fixture comparison](../scripts/check_bindgen_fixtures.py).

```sh
python3 -B scripts/check_wit_fixtures.py "$RUST"
python3 -B scripts/check_bindgen_fixtures.py "$RUST" --execute-hosts --compile-guests
```

The script takes WIT and option sets from all 13 integration tests at `2fe6f48`, expands the wide flags fixture and reconstructs the multi-file package. The first run matched 7/24 CLI invocations. Host generation and initial guest support raised that to 21/24. Guest lists, resource ownership and mixed types with spilled arguments brought it to 24/24. All three original host checks compile and run with the Rust test shim. All nine wasm32 checks pass, including the two expected ownership errors. The native Rust arithmetic harness checks overflow in list allocation sizes.

[Node tests](../tests/fixtures/bindgen) run the original compiled guest implementations for nested lists, resources and mixed types. They check repeated option round trips, transfers through lists and records, destructor counts, 17-argument imports and exports, all four variant cases and the error return. These checks cover specific WIT packages. [Guest flattening](../src/bindgen/guest_flat.goose) recursively lays out record fields and joins the overlapping slots of variants, options and results. The 18 additional comparisons with Rust `6946bfe6` cover nested records, reference ownership, float and integer conversions and the 16-slot boundary. With `--guest-execution` each generated guest compiles for Wasm32. A Node host passes four variant cases through a guest export and import ten times, checking the bits of a NaN, zero extension of a signed 32-bit value, a high-bit integer, a UTF-8 string and post-return cleanup. The generator limits recursive guest layouts to 48 levels and guest field names to 4,000 bytes. General package resolution, serde compilation and complete Rust library compatibility remain open.

Run `python3 -B scripts/check_bindgen_macro.py "$RUST"` on Linux x64 to test the original Rust procedural macro as a consumer. The [test adapter](../scripts/check_bindgen_macro.py) compiles the original macro source against a temporary library that redirects inline and path-based generation to the [Goose API driver](../src/test_bindgen_macro.goose). It checks that rustc dependency tracking includes every WIT fixture. All six original integration tests passed with both generators. They include actual sync and async component calls, a file, a multi-file package, malformed input diagnostics and a wasm32 guest. Rust supplies the token parser, procedural macro ABI, AOT host and component host. The adapter runs only during tests. A distributable replacement for the Rust proc macro and a Goose implementation of the component host remain separate work.

## Direct Goose interpreter host

On Linux x64, `wtime-goose` can compile a single-use guest with loops to a private native Store image after validation and import binding. It requires a zero-argument, void `_start`, one bounded unshared memory with 64 KiB pages and supported `goose` or `env` imports. The host can reserve up to 64 GiB of virtual address space for memory64 and commits pages on demand. Callbacks use bounds-checked memory access. File, environment and argument imports can reenter `goose.reserve` on the suspended guest stack. The host checks the returned pointer after any memory growth.

On a native trap, the interpreter can reconstruct the Wasm backtrace. It reuses recorded file, environment and clock results and suppresses writes already sent to stdout. After 65,536 recorded calls or 16 MiB of recorded data, the next external operation transfers execution back to the interpreter. Shared memories, relaxed SIMD and unsupported imports stay on the ordinary runtime. There is no new user-selectable execution mode.

[The import comparison](../scripts/check_goose_imports.py) checks file contents as well as output and exit status. Its memory32 and memory64 cases append to a file, read it back through a callback that grows memory, append again, then return, trap or exit. The memory64 callback writes above 4 GiB.

Build the Rust oracle in the 2fe6f48 checkout with `cargo build --locked --manifest-path tools/wtime-goose/Cargo.toml`. Run `python3 -B scripts/check_goose_host.py --oracle /path/to/rust/tools/wtime-goose/target/debug/wtime-goose` in the Goose checkout. It compares process exit codes and both byte streams for the same Wasm binaries. For timing reports it checks field names, value types, engine and tier labels and the sum of phase durations.

The first run matched 1/30 cases. After aligning argument parsing, tier diagnostics, timing, entrypoints, traps and unsupported imports, all 30 match. Three additional memory and abort cases also pass. As in the Rust default build only the decoded tier name is accepted for execution. The runtime keeps its automatic execution policy. The bootstrap exposes file operations as booleans, so only common file errors can be inferred.

Run `python3 -B scripts/check_goose_imports.py --oracle /path/to/rust/tools/wtime-goose/target/debug/wtime-goose` for direct imports. All 134 cases match Rust v0.15.0 on Linux x64. These include the Rust numeric input and float layout examples, nested calls to the guest's `goose.reserve` during memory growth, file contents after append and overwrite, duplicate definitions and invalid signatures. [Test code](../src/test_goose_host.goose) also checks the 11 normalization cases and the wide integer boundaries from Rust. CI builds the pinned Rust host only as a test oracle.

The [direct host](../src/goose_host/host.goose) implements the Goose guest convention for packed and wide slices. It buffers stdin once, with separate offsets for numeric input and file descriptor reads. Its WASI imports use 64-bit sizes and iovecs even for a memory32 guest. Keep this interface separate from Preview 1 below. Buffering and staging data across nested callbacks both consume extra memory. Platform-specific filesystem behavior and experimental executor features need separate verification.

### Direct compiler and example workloads

Use the Rust checkout at `2fe6f48` and the goose-to-wasm checkout at `45eb0c7` specified in its `tools/wtime-goose/README.md`. These commands build test inputs with the original compiler. The wtime implementation itself still builds with goosew and the previous wtime-aot.

```sh
cargo build --locked --release --manifest-path "$RUST/tools/wtime-goose/Cargo.toml"
(
  cd "$GOOSE_SOURCE"
  python3 -B scripts/bootstrap.py
  mkdir -p build/cmp
  for e in squares tour functions errors sieve sorting life maze sudoku vm; do
    python3 -B scripts/goose_wasm.py build "examples/$e.goose" -O2 -o "build/cmp/$e.wasm"
  done
  build/bin/goose selfhost/main.goose --stdlib stdlib --target wasm-direct -O2 --wasm-bundled-host \
    --wasm-initial-pages 65535 --wasm-max-pages 65535 \
    --wasm-region-profile bench/results/2026-11-21/shared-emitters/training.profile -o build/cmp/compiler32.wasm
  build/bin/goose selfhost/main.goose --stdlib stdlib --target wasm-direct -O2 \
    --wasm-memory64 --wasm-max-pages 262144 -o build/cmp/compiler64.wasm
  build/bin/goose selfhost/main.goose --stdlib stdlib --target wasm-direct -O2 \
    --wasm-memory64 --wasm-max-pages 131072 -o build/cmp/compiler64-8g.wasm
)
python3 -B scripts/check_goose_workloads.py "$RUST" "$GOOSE_SOURCE"
```

[The workload replay](../scripts/check_goose_workloads.py) reads both case manifests in the Rust checkout. It requires successful exit and identical stdout and stderr. It compares example output with the expected files. For compiler cases it changes the output destination from `/dev/null` to a temporary file and compares the generated Wasm byte for byte. Use `--only compile64-vm compile64-8g-vm` for a focused run.

All four memory64 compiler workloads originally exhausted the decoder’s instruction storage. A diagnostic build doubling the host’s virtual memory ceiling could load the larger module. Sharing index fields across mutually exclusive instruction operands fixed all four cases with the original build settings. All eight compilation cases and all ten example programs, including sorting, now match Rust. The direct host CI comparison includes a smaller reproducer with 2.4 million instructions. The original host failed it and the new host matches Rust on all 34 cases. Fixed-size regions still impose an upper bound on the number of decoded instructions. A longer-term option is to validate the module once and decode individual bodies on demand. This would require preserving offsets, error ordering and resource accounting across body loads.

## WASI Preview 1

On Linux x64 the [command runner](../src/wtime_run.goose) validates a raw core module once and compiles supported commands into a native image in memory. It uses the same [Store host](../src/wasi/store_host.goose) as a trusted precompiled module. External images still require `--allow-precompiled`. The default source path uses the interpreter for imported entry functions and non-function imports other than shared memories. The interpreter also handles valid commands that the native compiler declines before execution. Selection happens before instantiation. An error in a start function cannot cause a retry. The cache and Spectre paths continue to require compilation.

Run `python3 -B scripts/check_core_commands.py --oracle /path/to/rust/wtime-run` for the [Preview 1 command comparison](../scripts/check_core_commands.py). Against Rust `2fe6f48`, matching exit status, stdout and first diagnostic line improved from 10 of 16 to 16 of 16. All 16 raw results agreed with their own compiler’s images on both hosts, including the native frame locations. The two exception cases normalize the per-process exception address. Across compilers the only additional differences were six native code addresses. The comparison also checks three errors under raw execution, Spectre, caching and explicit compilation, including malformed input and a 66-memory module. Three more commands with a 65-argument declaration check exit, uncaught exception and suspension status. The interpreter reports the failure reason without a native address or native trace in these fallback cases.

The [WASI harness](../src/test_wasi.goose) uses the [two-page module](../tests/fixtures/wasi/preview1.wasm) emitted by `build_harness_wasm` in Rust v0.15.0's `tools/wtime-wasi/tests/wasi_preview1.rs`. All 36 imports are exercised at link time. The Goose test invokes the re-exported functions for argument and UTF-8 environment layout, stream limits and EOF, scatter/gather I/O, host and deterministic clocks, seeded and OS randomness, polling, missing memory, cancellation and exit. The CLI tests include exit 0 and 42 followed by an unreachable instruction, plus an actual trap. The test checks preopen names and one level of directory creation and removal.

After instantiation, `wwasi::wasi_attach_instance` binds the exported `memory` in the Store. An embedder can supply `wasi_add_env`, `wasi_stdin_bytes`, `wasi_deterministic_clock` and `wasi_deterministic_random`. The current Store holds one WASI context. Inherited stdin polling returns an event with `ENOSYS`. Captured input reports its remaining length or hangup. The system clock wait uses millisecond sleep slices.

### Native Preview 1 command runner

On Linux x64, [`wtime-wasi-run`](../src/wtime_wasi_run.goose) accepts a core Wasm command. It compiles the source in memory and calls `_start` with the native Store and the Preview 1 imports. The module path becomes the first guest argument. Use `--` before a path starting with a dash. The first `--` immediately after the path separates the module from guest arguments. Supply environment entries explicitly with `--env K=V`. The runner supports `--spectre`, `--fuel N` and `--epoch-ms N`. Components, threads and precompiled artifacts use `wtime-run`.

```sh
build/wtime-wasi-run --ro-dir ./input::/data --env MODE=read app.wasm -- arg
python3 -B scripts/check_wasi_run.py "$RUST" --wtime-aot "$WTIME_AOT_BIN"
```

The [comparison](../scripts/check_wasi_run.py) ran the three original Rust parser tests and all eleven `wasi_host.rs` tests on Rust `2fe6f48`. All passed. It then ran the original CLI consumer unchanged with the Goose executable, including the read-only and writable directory mounts, argument and environment output, exit code 7 and interruption of an infinite loop.

All ten other host cases passed with [test adapters](../tests/fixtures/wasi/host_snapshot.rs.in). Four use the native runner. The import test executes its original `_start`. The other three add a wrapper to return the observable portion of guest memory so the Rust assertions can check it. Six use the [Goose embedding harness](../src/test_preview1_files.goose) to keep one Store across calls, supply deterministic inputs and inspect memory. This covers the guest behavior, including the directory pagination and clock assertions. It does not establish source compatibility with Rust's linker or context builder.

The runner matched Rust on exit status and both output streams in 40 command comparisons. Seven further comparisons check the complete `poll_oneoff` result for inherited streams, including a clock competing with stdin, data, EOF, invalid descriptors, write capacity and event order. All seven initially failed. The Linux native host now waits for inherited descriptors and uses the kernel's available byte count. All seven match. The [Linux reactor](#linux-socket-reactor) has a separate test suite for persistent registrations.

The [native embedding example](../src/test_wasi_embedding.goose) ports the compile-only Rust documentation example. The comparison runs it with a guest that checks the read-only mount's inherited rights, returns arguments, environment and guest mount name in captured stdout, and exits with status 23.

The [host comparison](../scripts/check_wasi_run.py) runs all 29 Rust host library unit tests on Linux x64, separately from the CLI and integration tests. All 29 passed on Rust. The table distinguishes direct comparisons from related coverage.

| Rust library tests | Count | Goose evidence and gaps |
| --- | ---: | --- |
| Unix filesystem | 6 | [Independent cursor comparison](#incremental-directory-reads) and related guest tests for append with positional writes, relative paths, symlink timestamps, swaps and trailing dots. The five guest tests exercise overlapping operations through WASI. |
| Unix pipe poll | 1 | Empty, readable and closed inherited pipes compared through the command runner. |
| Thread ID allocation | 1 | [Wrap, exhaustion and reuse](#wasi-threads-in-core-commands) exercised on Goose. |
| Shutdown | 4 | [Process and thread signals, failed callbacks and replacement handlers](#linux-shutdown-signals) tested in an adapted Goose embedding. |
| Reactor | 7 | [Four Linux library cases](#linux-socket-reactor) passed on both hosts for interests, reserved tokens, timeouts and registration. The kqueue receipt, Windows wake and WSAPoll layout tests remain Rust-only. |
| Windows files and clocks | 10 | The [flags guest](../tests/fixtures/native-wasi/flags.wat) exercises the Windows flag update cases and checks errors, retained flags and file creation on both desktop hosts. Eight filesystem helper tests and one CPU clock conversion test remain Rust-only. |

### Incremental directory reads

The [Linux directory reader](../src/wasi/directory.goose) reads up to 4 KiB at a time and skips the two dot entries. Preview 1 returns the original filename bytes. The embedding cursor and Preview 2 and 3 components replace invalid UTF-8 subsequences with U+FFFD. In the previous implementation a filename containing byte `ff` caused a Preview 2 error and a failed Preview 3 stream. Both now return the expected string.

Use `open_dir_cursor(files, id, cursor)` in [preview1_files.goose](../src/wasi/preview1_files.goose) to open an independent stream with the guest descriptor's read-directory rights. Pass the cursor by mutable reference to `read_batch(cursor, max_entries, max_bytes, entries, names)`. Each entry indexes the output name buffer with `start..end`. The two limits apply to the number of records and to the cumulative cost of 24 bytes plus the raw name length per record. The call stops after reaching either limit and returns EOF and a WASI errno. It closes the stream at EOF. Use `close_dir_cursor` to stop early. Each cursor has one owner. Concurrent users need separate cursors or external synchronization.

Run `python3 -B scripts/check_wasi_run.py "$RUST"`. The [Rust driver](../tests/fixtures/wasi/dir_cursor.rs.in) and [Goose driver](../src/test_dir_cursor.goose) matched on two interleaved cursors after closing the preopen, using the original 55-file case, mixed file types with three invalid names, and an empty directory. Checks include zero limits and repeated EOF. The Preview 1 command comparison also verified preservation of the invalid byte in the complete listing.

### Preview 1 files on Linux x64

On Linux x64, `wtime-wasi`, `wtime-wasi-run` and `wtime-run` accept `--dir HOST`. The two native command runners also support `--dir HOST::GUEST` and `--ro-dir HOST::GUEST`. They share the private file operations used by Preview 2. Guest file numbers are separate from host descriptors. A file opened for append keeps a separate OS append handle so positional writes can still overwrite existing data. The Preview 1 standalone tests expect `ENOTSUP` for timestamp changes on a symlink with following disabled. The native Preview 1 and Preview 2 hosts update the symlink itself in that case. The lifecycle test now verifies that its target keeps the original timestamp.

The native host reads directory records in 4 KiB batches. It saves the Linux position of the last complete record alongside the guest cookie. Short buffers can return a partial record, and the next call can request the complete record again. The standalone host keeps sorted names. In an exact comparison on a directory with 260 children, 11 of 14 pages differed when the native host also sorted names. All 14 pages now match Rust, including rewinds and partial headers.

Embedders with the native imports can create a [`Preview1Files`](../src/wasi/preview1_files.goose) per Store. Call `p1_mount` for each host path and guest name, pass the table to `wasi_dispatch_files` for all callbacks, then call `p1_close_all` on teardown. The direct bootstrap host has only path operations, restricts directory mutations to direct children and returns `ENOSYS` for operations requiring file handles.

Run the [filesystem comparison](../scripts/check_wasip1_files.py) against a Rust v0.15.0 checkout with the same bootstrap tools as above.

```sh
python3 -B scripts/check_wasip1_files.py "$RUST"
```

All seven filesystem tests in `tools/wtime-wasi/tests/wasi_preview1.rs` passed on Rust and Goose, up from zero on Goose. The script runs the Rust tests first. In a temporary copy it replaces the test harness and mount builder with a pipe to a [Goose test process](../src/test_preview1_files.goose). It reads the virtual clock from that process. The original guest bytes, memory operations, expected values, external writes and thread interleavings stay in the comparison. The tests cover the full file lifecycle, sorted and paginated directory entries, rights reduction, rename, path traversal, symlinks, timestamps, create and truncate flags, concurrent append and positional writes.

A second module adds five imports missing from the original guest. Both hosts pass the extra case for file timestamps, hard and symbolic links, short readlink buffers, renumbering standard streams and polling an open file after moving it to descriptor 1024. The comparison targets the standalone Rust library on Linux x64. Other operating systems, every combination of errors and rights, and the separate native worker tests still need verification.


## Guest heap and explicit collection

Call `wrt::store_collect` to trace the Store. Live guest objects keep their slot and generation while the collector compacts their payloads. Reachable descriptor links, exception payloads, active frames, host callback arguments, saved continuations, element segments, tables and globals participate. A failed mark leaves the heap intact. The collector reuses retired slots with a new generation.

Returned references remain published until the caller passes the values to `wrt::release_published`. To keep a separate registration, call `wrt::root_value` for a value or `wrt::gc_root` for a struct, array or continuation. Clone registrations with `wrt::clone_root` and explicitly call `wrt::release_root` for each registration. Copying a Goose token does not increment its registration count. This differs from Rust's automatic release on drop. The collector also visits the live ranges of parked worker stacks. Restoring or cancelling a worker clears its parked range.

Use `create_extern_ref` to publish an identity or `create_owned_extern_ref` to attach an opaque host resource key. Both return Store-bound values. For owned resources, `store_collect_with_release` calls the host release callback once per unreachable resource after a successful sweep. Plain `store_collect` queues releases until `drain_external_releases`. Call `close_externals` at teardown to release the remaining resources. A host must supply its own resource storage and release callback. Rust owns a type-erased value and runs its destructor automatically.

[The GC harness](../src/test_gc.goose) covers the nine cases from Rust's `gc.rs`, including a 50,000-object chain, overlapping copies, cycles, generation reuse and rollback after a mark budget failure. It also checks the three t124 exception cases, individual root providers and reentrant callbacks. The x64 charge for a guest allocation is 80 bytes plus 32 per field, measured with Rust v0.15.0 `Store::gc_payload_bytes` on empty structs and arrays with 0–128 elements. These are policy units. Actual Goose allocations and retained buffer capacities can differ.

The test driver extracts the importing module from [T163](../tests/fixtures/interactions/captured-descriptor.wast) and supplies a collecting host function. Against Rust 2fe6f48 on x64, the nine heap limits 79, 80, 191, 192, 303, 304, 415, 416 and 417 bytes yielded matching results and reclamation counts. At 416 bytes the collector keeps three objects, reclaims one and leaves 336 bytes charged. The guest resumes and returns 77. A second collection reclaims the remaining three objects. These checks run in `python3 -B scripts/test.py`.

## Continuations at the host boundary

[The continuation harness](../src/test_continuations.goose) loads six [binary fixtures](../tests/fixtures/continuations) copied from the byte constants in Rust v0.15.0's `crates/wtime-runtime/src/continuation.rs`. It checks generator binding, single use, nested prompts, exception handlers, collection of detached frames and switching. For an unhandled suspension, pass `wtype::val_ref(outcome.continuation)` back to the guest's resume export. The continuation takes the tag's result types and returns the outermost guest function's result types. Its saved fuel limits the resumed segment. Release the published reference when finished.

For callbacks that forward another invocation, use `invoke_func_with_outcome`. Return a `RunOutcome` whose result or payload range refers to the same Store's `last_results`. Use `stack_result` for callbacks that already consume arguments and put the results on the operand stack. A direct host call can forward a ready continuation with a matching tag, payload and resume signature. A guest call through a host import cannot capture the native callback frame. Exceptions can propagate to a guest handler. A nested invocation returns uncaught exceptions to its own caller.

[The extra boundary fixture](../tests/fixtures/continuations/boundary.wat) binds arguments in separate invocations with collection in between and injects an exception into another module's suspended frames. Together the harness and fixtures exercise the scenarios from all 17 Rust `continuation.rs` tests. The Goose versions of the multiple-bind and throw-by-reference tests use guest exports in place of Rust's internal instruction API.

The CLI follows Rust v0.15.0's actual default configuration, which enables all Phase 3 features. Both CLIs still describe stable core as the default in their help text. Specify `--profile stable-core` for that feature set. `scripts/check_cli.py` compares both profiles and the default, including the payload and reference representations on stdout and stderr.

The harness exercises repeated capture, rooting, cancellation, reset and collection over 64 cycles. `store_cancel` is cooperative. It takes effect on entry or between source instructions. The standalone bootstrap does not provide an asynchronous interrupt for a running register loop.

### Continuation budgets and unwinding

The [continuation comparison](../scripts/check_continuations.py) runs 18 default Rust library tests, verifies the six binary fixtures against the Rust source and runs the Goose continuation harness. For p079 it compares both APIs on four alternating captures at depths 32 and 0. On Linux x64 the retained charges were 11,088 and 1,040 bytes respectively. Both returned 1,537 and 1,009. After resume, a cloned object root kept the consumed identity alive with a 280-byte signature and an 80-byte GC object. Releasing the last clone and collecting reduced both charges to zero. Rust also checks its physical allocation capacities internally. These comparisons verify Goose's public accounting.

The same probe checks foreign references, then retries a reclaimed handle after slot reuse. Rust and Goose report `stale GC reference` for guest calls with correct or incorrect arity, host results, suspension payloads, exception creation, global creation and mutation, and table writes. A consumed but rooted continuation still matches the abstract `cont` heap type. Trying to resume it again traps.

Call `wrt::continuation_bytes(store)` for the retained byte charge across live handles. A successful bind transfers the suspended body to the new handle. The old handle still owns its signature until collection. A failed bind preserves the ready handle. Resume checks the frame limit before taking the body. After that transfer, failure to restore local slots or labels consumes the handle. Throwing into a fresh continuation before its first instruction leaves the bound argument capacity charged until collection.

Run `python3 -B scripts/check_continuations.py /path/to/rust-checkout` after building the tools. For a separate build directory, add `--runner /path/to/wtime-conformance`. The [adapter](../scripts/check_continuations.py) runs 28 Rust tests from p024, p065 and p116 through p120 with all features. It measures 32 retained byte counts separately with the default Rust library. The [Goose harness](../src/test_continuation_api.goose) compares those counts and the observable runtime outcomes. These include collection during reentry, 31 fuel budgets with full 64 KiB memory comparisons, cancellation, stale and foreign references, failure recovery, exception identity and single-use resumption.

| Operation on Linux x64 | Default Rust and Goose byte charge |
| --- | ---: |
| p022 capture across two modules | 436 |
| p024 capture with one or four catch clauses | 820 |
| p024 capture with one nested handler | 820 |
| p024 capture with four or five nested handlers | 1,076 |
| p022 and p024 after resume and collection with the consumed handle rooted | 280 |
| p065 capture with ordinary or exact references | 596 |
| p065 after resuming either capture | 280 |
| p118 capture | 564 |
| Bind one object, keeping both handles | 936 |
| Collect the old handle | 656 |
| Resume the bound handle | 244 |
| p119 nested capture | 1,264 |
| Throw into the suspended frames and catch | 280 |
| p120 after switching to a worker and returning, before collection | 1,048 |

The p065 provider and consumer share a tag whose result is a struct reference. The harness checks a local of 13 and an operand of 99 on both sides of suspension. A wrong type, a foreign Store, cancellation and repeated frame limit failures leave the continuation available. The capture fails at a 595-byte limit. Separate cases check exception payloads, vector and reference locals, and collection with one live object while a host callback creates 17 more instances and calls a second guest.

The p120 switch preserves a local across a worker call. The function returns 9 with 18 or 19 fuel units and exhausts every smaller budget. A depth limit of two rejects the transfer. Capping retained bytes at 1,048 rejects the switch because the temporary charge exceeds the final charge. With only nine fuel units, fuel exhaustion takes precedence. The second fixture checks the entire 64 KiB memory of both Stores after cancellation, foreign resume and successful resume. A consumed handle traps until collection, after which the same reference produces a Host error.

The p024 fixtures also check overlapping branch results, loop parameters, branch table targets and catch order. In each of the six new capture cases a second resume traps. After releasing the root and collecting, both the continuation charge and the live GC payload fall to zero.

The original pooled estimate charged 288 bytes for the p118 capture and admitted a bind under a 564-byte limit. Goose now tracks signature, argument buffer and segment charges separately from the shared storage pools. The policy follows the default 64-bit Rust layout, including 144-byte frames. The all-feature Rust build has 184-byte frames. Cross-build byte counts, arbitrary allocation histories and the Rust compact executor's dispatch counters remain outside this comparison.

## Failed instantiation

Run `python3 -B scripts/check_rollback.py /path/to/rust-wtime` after building the conformance runner. The [comparison](../scripts/check_rollback.py) runs 10 Rust library tests, regenerates nine Wasm inputs from their constructors and checks the [fixtures](../tests/fixtures/rollback) byte for byte. [The Goose tests](../src/test_rollback.goose) cover the corresponding failures and an externalized GC object round trip. They check that both a GC object and an exception preserve a function published by a failing host callback. A separate growth test interleaves imported and private memory writes before a start trap.

The probe compares an element trap and 13 sets of roots at each work limit from 0 to 10. A start function traps after allocating a private page. The Store budget fits only one page, so creating another one tells the host whether rollback retired the failed instance. Against Rust `2fe6f48`, Goose `4f91aa7` differed on 35 allocations and one trap message. All 144 results now match, including repeated references, a suspended frame holding a GC object and a nested start inside a direct host callback.

Rollback charges one unit for each root, including scalar globals and direct host arguments, and one per pending reference before deduplication. Repeated references count each time, but the walk expands an object only once. Scalar fields and frame headers cost no additional work. Ordinary collection keeps its separate budgets for providers, registrations and marking.

Private allocations made before any possible escape can be discarded without scanning existing roots. Once an element has been written to an imported table or a start function has run, the runtime traces preexisting and host-visible roots before reclaiming the new instance. This preserves a function, continuation or tag reachable from the caller. A failed trace, a changed link or new host allocations during the callback can conservatively retain the instance. Imported memory and table writes and growth survive. Failed start backtraces retain function metadata independently of the reclaimed slots. Raw numeric function addresses are still local indices. Store-bound function references check ownership and generation.

A start function and a subsequent export each receive the configured fuel allowance. Reentrant guest invocations restore the caller's remaining fuel. A resumed worker continues with the remaining fuel from its previous slice.

## Automatic optimization

All Store callers use the same execution policy. The engine records loops and direct calls while mapping control flow. On first invocation of a candidate it lowers the reachable guest functions to register bytecode and caches the result by function body. When a target is unsupported, execution starts in the general interpreter. It can lower a self-contained loop inside a void block even when the enclosing function makes host calls. The loop must have scalar locals, no calls, no nested control constructs and no branch past the block. The [Store tests](../tests/fixtures/conformance/store_calls.wast) check early exits, a live operand below the block and the effects of stores before a trap. Fuel and scheduler quanta keep execution in the general interpreter. A trap after execution begins preserves earlier writes and never triggers a retry.

The x64 AOT compiler validates the entire module, then links each function in definition order. Export order does not select optimizations. Direct compilation and `build --cache` use the same compiler. Default, `--baseline` and `--baseline --incremental` builds have separate cache keys. Direct baseline compilation still uses the ordinary emitter. The former Rust Store settings `ShortRun` and `FastCompile` require no Goose equivalent. Feature profiles, output backends and the bootstrap compiler’s own optimization flags remain separate.

For Linux x64, `build --backend x64 --cache DIR --baseline --incremental` saves relocatable function bodies in a checksummed snapshot. The compiler identity, build configuration and sections outside the code section must match. Goose validates the module on every artifact miss, relocates eligible unchanged bodies, and rebuilds the entry points and linker stubs. It uses a stable stack calling convention. When at least two functions need compilation, the compiler can split the work across the main thread and workers. The default enables parallel work at 128 KiB of input. Explicit `--jobs N` applies even to smaller inputs, subject to available processors and a maximum of 16 lanes. Each worker validates the complete input before emitting its assigned bodies. This adds startup cost. The main thread links in definition order and can regenerate unavailable worker output. Set `WTIME_AOT_TIMINGS=1` to see the lane count and the number of bodies actually linked from workers. The incremental comparison checks eight parallel builds and edits against cold serial output, including execution and traps. Managed GC, exceptions and host tail calls disable reuse. The V2 standalone snapshot stores each body’s read-only data, including aligned SIMD constants and jump tables. It rebases references to that data and resolves relative entries within the body before reuse. Store snapshots retain their existing format.

Set `WTIME_AOT_TIMINGS=1` to see reuse counts on a cache miss. Run [the incremental comparison](../scripts/check_x64_incremental.py) with `--oracle "$RUST_AOT"` to replay six edits with four of five functions reused and four edits with three of four reused. The latter combine SIMD constants and jump tables in executables and shared libraries. The test checks moved call targets, a table trap, clean build bytes and recovery after a truncated snapshot.

## Comparing performance

Build the previous Rust release binaries together in one directory and pass that directory to the comparison script. For a three-way comparison, supply the build directory of an earlier Goose revision and keep the validation input fixed across runs.

```sh
python3 -B scripts/compare.py /path/to/rust/release --runs 9 \
    --before-build /path/to/earlier/build --module /path/to/fixed.wasm
```

To include the installed Linux x64 compiler's entry point and file handling, package the executable first. Use a fixed Wasm module and a release build of the reference checkout. The direct host comparison uses the prebuilt input modules in `$MODULES`.

```sh
python3 -B scripts/package_aot.py --compiler build/wtime-aot.host.elf build/installed-aot
python3 -B scripts/compare.py "$RUST_TOOLS" --installed-aot build/installed-aot \
    --module "$FIXED_WASM" --runs 11 --report build/paired.json
python3 -B scripts/check_main_kernels.py "$RUST" --compiler build/installed-aot \
    --rounds 5 --report build/kernels.json
python3 -B scripts/check_goose_workloads.py "$RUST" "$GOOSE_SOURCE" \
    --modules "$MODULES" --rounds 3 --report build/direct.json
```

`compare.py --verify-only` skips timing. A second loop with a nonzero result detects compilers that accidentally return success without computing the sum. The installed compiler must produce executable files on its own. Kernel comparisons start with fresh caches each round and check the returned artifact on a hit. Direct host comparisons require the same status, stdout, stderr and generated Wasm. Keep the JSON reports for individual timings and tool identities.

The script rotates execution order and discards two warmups. It reports median elapsed and child CPU time in milliseconds, including process startup. By default it runs the Goose ELFs directly, checks CLI results against Rust and checks the exit status of both native programs. The native loop tests a case that x64 can reduce to arithmetic, so its time includes very little guest execution. Compare other loop shapes before extrapolating.

* `check` and `exports` validate common bodies directly from the input using the leaf scanner (`sv_scan_fast`) with pre-packed call signatures and deterministic largest-first parallel scheduling (`sv_body_order`) across worker lanes. Unsupported bodies and failed checks go through the full decoder and validator. `hints` retains instruction offsets.
* `wtime-cli run` executes small (`<= 4096` B), import-free, single-shot scalar/memory/table modules (including memory64/table64) through the zero-heap-region [direct_run](../src/runtime/direct_run.goose) path after strict validation, falling back to the full `Engine` + `Store` on any trap, fuel limit, error, or unsupported construct.
* Single-module tools decode into the engine's own storage. Small first `i32` memories up to 1 MiB use flat storage and migrate to sparse pages on growth past that bound; `i64` memories stay sparse. Unthrottled register-bytecode execution runs in the zero-call `fast_exec_core` leaf loop and retires one-shot `FOP_CONTROL` metadata checks after first initialization.
* The x64 compiler optimizes independent integer inductions and sums in counted loops, uses a private hybrid fast calling convention (up to 5 scalar parameters in GP registers, 6–12 on the stack, up to 4 `v128` parameters in `XMM0`–`XMM3`, and void/scalar/`v128`/two-scalar returns), runs unified backward liveness with write-back GP/XMM caches, SSE4.1 `pextrq`/`pextrd` lane extraction, non-wrapping bounds subsumption, short-circuited `cmp|or|if{trap}` chains, 16-byte standalone frame and loop alignment, and deduplicated out-of-line cold trap, guard, call, and `memory.copy` stubs at the end of `.text`. On Linux x64, large standalone modules (`>= 128 KiB`) compile across parallel worker processes in [x64_parallel.goose](../src/aot/x64_parallel.goose) with deterministic chunk merging. Standalone memory64 reservations support up to 256 GiB (`512 GiB` for private hosts) using `MAP_NORESERVE` + `PROT_NONE` with incremental `mprotect` on `memory.grow` to avoid THP zero-fault overhead. The external ABI is unchanged.
* A normal build stages generated sources at stable paths inside the `goosew` cache. A concurrent build encountering an occupied staging directory uses its own temporary directory. The private Linux linker is compiled to Wasm for its content hash, and bootstrapped to native code only on a host cache miss. It reuses the native executable only when the bootstrap compiler, backend, Wasm and executable contents match the previous build. Use a fresh output directory to time cold builds. An unchanged rebuild measures cache reuse. Edit a source file to measure the cost of recompiling changed code.

Latest Linux x86-64 `scripts/compare.py --runs 9 --module build/wtime-cli.wasm` medians against Rust `2fe6f48` release binaries (all 10 rows faster on both wall and CPU time):

| Benchmark | Rust wall (ms) | Goose wall (ms) | Wall ratio | Rust CPU (ms) | Goose CPU (ms) | CPU ratio |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `memory64` | 3.420 | 2.568 | 0.75x | 0.693 | 0.257 | 0.37x |
| `check` | 15.596 | 9.918 | 0.64x | 49.805 | 29.996 | 0.60x |
| `exports` | 62.579 | 26.575 | 0.42x | 66.217 | 40.221 | 0.61x |
| `loop 1M` | 19.863 | 1.289 | 0.06x | 19.555 | 1.203 | 0.06x |
| `fib(26)` | 42.750 | 13.553 | 0.32x | 41.997 | 13.401 | 0.32x |
| `memory 10x64KiB` | 8.541 | 1.281 | 0.15x | 8.408 | 1.206 | 0.14x |
| `compile loop 50M` | 0.952 | 0.941 | 0.99x | 0.871 | 0.852 | 0.98x |
| `native loop 50M` | 11.136 | 0.153 | 0.01x | 10.960 | 0.083 | 0.01x |
| `compile fib(36)` | 1.014 | 0.973 | 0.96x | 0.981 | 0.859 | 0.88x |
| `native fib(36)` | 63.562 | 35.069 | 0.55x | 63.005 | 34.755 | 0.55x |

End-to-end `goose-to-wasm` self-hosting benchmark (`selfhost/main.goose`, 75.2k LOC; 9.97 MiB input Wasm, 2,957 defined functions; 7 alternating runs on AMD Ryzen 7 7800X3D, bit-exact `-O2` output SHA-256 `6a3454a9f3fb3862...`):

| Workload | Goose x64 (`x86-64-v2`) | Rust `2fe6f48` (`generic` v2) | Goose / Rust v2 | Rust `2fe6f48` (`native`) | Goose / Rust native |
| --- | ---: | ---: | ---: | ---: | ---: |
| AOT compile (`9.97 MiB` Wasm) | 215.6 ms (2105.7 ms CPU) | 253.8 ms (2932.4 ms CPU) | 0.85x wall (0.72x CPU) | 256.9 ms | 0.84x wall |
| `selfhost --check` | 1057.4 ms (1005.4 ms usr) | 1093.2 ms (1039.8 ms usr) | 0.97x wall (0.97x usr) | 1104.4 ms (1057.3 ms usr) | 0.96x wall (0.95x usr) |
| `selfhost -O2` | 1615.3 ms (1537.4 ms usr) | 1614.7 ms (1538.7 ms usr) | 1.00x wall (1.00x usr) | 1604.4 ms (1539.7 ms usr) | 1.01x wall (1.00x usr) |
| End-to-end (`AOT + --check`) | 1273.0 ms | 1347.0 ms | 0.95x | 1361.3 ms | 0.94x |
| End-to-end (`AOT + -O2`) | 1830.9 ms | 1868.5 ms | 0.98x | 1861.3 ms | 0.98x |

`wtime-aot` self-hosting (`--jobs 1`) reaches a bit-exact fixed point (`self1.elf == self2.elf`), and default parallel x64 compilations are bit-exact across repeated runs.

### Profiling a Pen game on Linux x64

Use the same game directory and Pen executable for both runs. Build each library from the same **Pen-adapted** Wasm input with `--backend x64 --cdylib --target-cpu native --jobs 0`. Pen adapts guest imports and exports before passing the module to its external compiler. Capture the input at that boundary. Compiling the raw game file may leave Pen unable to find the required exports.

```sh
python3 -B scripts/profile_pen.py --pen "$PEN" --game "$GAME" --cpu 0 \
    --rounds 5 --frames 6000 --sample --report build/pen-profile.json \
    "$RUST_LIBRARY" "$GOOSE_LIBRARY"
```

To include C compilation, give the profiler the adapted module and two or more compiler executables. Each compiler gets an empty cache. The profiler measures elapsed and CPU time, repeats the build, verifies that the artifact path and content match, then runs the resulting library.

```sh
python3 -B scripts/profile_pen.py --pen "$PEN" --game "$GAME" --cpu 0 \
    --compile-c "$ADAPTED_WASM" --jobs 0 --report build/pen-c-profile.json \
    "$PREVIOUS_AOT" build/wtime-aot "$RUST_AOT"
```

The profiler compares the complete packet trees for 120 frames before collecting timings. It pins the benchmark to one CPU and alternates library order. The report keeps all rounds and library hashes. Linux `perf stat` counts user-space events for the entire Pen process, including startup and snapshots. Pen reports guest timing separately. Compare the same number of frames. A slower wall time with similar cycles can reflect scheduling delays.

With `--sample`, a separate run samples cycles at 3 kHz. The JSON maps hot instruction file offsets to sample counts for each library. Use `readelf -WS` to map the file offsets into the text section and `objdump -d -M intel` to inspect the surrounding instructions. Samples can land after the instruction that caused a stall. Confirm the suspected cost by changing one thing and repeating the packet and counter comparison.
