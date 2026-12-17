# Native embedding examples

Build the tools from the repository root, then run both [core examples](../scripts/check_examples.py) on Linux x64.

```sh
python3 -B scripts/build.py --target wtime-conformance --target wtime-cli
python3 -B scripts/check_examples.py
```

The script compiles each host with `goosew` and the previous `wtime-aot`. Set `GOOSEW` and `WTIME_AOT_BIN` if needed. The executables and the generated guest module go into `build/examples`. Pass `--reference /path/to/rust-checkout` to compare the guest bytes and both programs' output against Rust v0.15.0.

- [Host functions](embedding.goose) defines `host.add`, invokes it with two integers and prints `20 + 22 = 42`.
- [Suspension](suspension.goose) loads [a guest](suspension.wat) that suspends with 7. The host retains the continuation across garbage collection, resumes with 9 and releases the root. A second collection checks that no objects remain live.
- [Native WASI](../src/test_wasi_embedding.goose) sets arguments and an environment variable, preopens a read-only directory and captures stdout. Run the [native host comparison](../docs/development.md#native-preview-1-command-runner) to exercise this example with a guest.

## Memory64 and table64

The [memory64/table64 fixture](memory64-table64.wat) uses i64 addresses and table indices while allocating one page and one element.

```sh
build/wtime-conformance encode examples/memory64-table64.wat -o build/examples/memory64-table64.wasm
build/wtime-cli --profile all-phase3-core run build/examples/memory64-table64.wasm memory_roundtrip
build/wtime-cli --profile all-phase3-core run build/examples/memory64-table64.wasm table_size
```

The results are `I32(42)` and `I64(1)`. The explicit maximums prevent growth.
