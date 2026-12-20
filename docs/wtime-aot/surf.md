# Goose Surf hosted x64 probe

[Issue #39](https://github.com/mewhhaha/wtime/issues/39) uses the trusted
[Surf engine at 19a517dd](https://github.com/mewhhaha/goose-surf/tree/19a517dd104d188caad46e74c5f99b28182c9d3f).
The [test host](../../tests/fixtures/aot/surf-host.c) binds exactly its 40
imports using [typed callbacks](x64-abi.md#typed-host-callbacks-on-linux-x64).
It is a fixture for this specific build. It relies on the trusted engine to
manage native codec handles. Never link an arbitrary Wasm module into it.

The dynamic loader maps the library before Surf's unchanged sandbox runs.
The host links Surf's own sandbox and prelude sources. The browser continues
to use its original page factory, Landlock, seccomp and resource limits.
The test host is separate from the wtime build and runtime.

## Results

Linux x64, Ryzen 7 3800X, Goosew v2026.6-1 (Surf's pin), Clang 23.1.7,
`-O2`. Both builds used unmodified engine sources and embedded their own
startup data. The memory64 Wasm SHA-256 was
`c3ccc1edf35da2316aed8f4918b99f896f260834f1de7df764e59ca3284aeeab`.

| Wall time | Clang | wtime x64 |
|---|---:|---:|
| Goose to C or Wasm | 2.013 s | 2.251 s |
| C to object or Wasm to shared library | 94.623 s | 0.537 s |
| Combined cold compiler stages | 96.636 s | 2.788 s |
| Offline suite, median of six | 0.550 s | 1.471 s |

One uncached compile per path on a shared machine. These are compiler
timings, excluding host builds, linking and startup data generation.
The offline timings alternate order and include the Python driver, seven
fresh engine processes per run, DOM and microtask checks, PNG pixel
comparisons, JPEG and WebP captures. The hosted path took 2.67 times as
long on this workload. Both passed all six runs and the native limits,
origins and connections suites.

**Remaining Surf compatibility issue.** Clang passed `test/target-start.mjs`.
The unmodified Wasm engine passed worker startup and debugger checks, then
aborted in the focus cases at `src/es_core.goose:3920`. The expression
`es.b_ext[bx_ext_at(es, b)].imh = v` can grow the array while evaluating
its index. A minimal grow-inside-index assignment also failed under Goosew's
Node runner without wtime. Evaluating the index first in the affected
setters passed the focus suite in a separate diagnostic build. No such
edits were used for the results above.

## Reproduce

Use a disposable checkout of that Surf revision with the browser build
dependencies, Brotli development libraries, and Playwright Core 1.65.1
under `$KITESURF_TEST_DEPS/node_modules`. Set `WTIME` to this repository
with `build/wtime-aot` built. Run from Surf's root in Bash. The commands
replace the engine in this disposable build only.

```bash
set -euo pipefail
KS_BUILD_TIMINGS=1 bash build.sh --browser
cp out/ks-engine out/clang-engine
time toolchain/goose-to-wasm-v2026.6-1-linux-x64/bin/goosew src/ks_engine.goose \
    --target wasm-direct --wasm-memory64 --wasm-bundled-host --wasm-max-pages 262144 -O2 -o out/engine.wasm
time "$WTIME/build/wtime-aot" out/engine.wasm --backend x64 --cdylib --typed-callbacks -o out/engine.so
link_engine() {
    clang -O2 -DKS_BROTLI -DKS_BROTLI_STREAM -fstack-protector-strong -fPIE -pie \
        -Wl,-s,-z,relro,-z,now -Wl,-rpath,'$ORIGIN' "$WTIME/tests/fixtures/aot/surf-host.c" \
        src/native/sandbox.c src/native/prelude.c "$@" -Lout -l:engine.so -lm -ldl \
        -lbrotlienc -lbrotlidec -o out/aot-engine
}
link_engine
mv out/assets/web.seal out/clang.seal
out/aot-engine --record-startup out/assets >out/web.slots
mv out/web.slots out/assets/web.slots
out/aot-engine --record-prelude out/assets >out/aot.raw
python3 -B tools/pack-assets.py --embed out/assets out/ks-prelude.h <out/aot.raw
link_engine -DKS_PRELUDE_EMBEDDED -Iout
cmp out/assets/web.seal out/clang.seal
for pair in 'clang aot' 'aot clang' 'clang aot' 'aot clang' 'clang aot' 'aot clang'; do
    for engine in $pair; do
        cp "out/$engine-engine" out/ks-engine
        time python3 -B test-engine-offline.py
    done
done
for engine in clang aot; do
    cp "out/$engine-engine" out/ks-engine
    for test in native-limits native-origins native-connections target-start; do
        node "test/$test.mjs"
    done
done
```
