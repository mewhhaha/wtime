# CLI, Source Layout, & Development (Goose)

Detailed reference for building, running, and testing the pure-Goose rewrite of `wtime`.

---

## Source Layout (`src/`)

All `wtime` libraries and tools are organized under `src/` with dotted Goose imports:

| Path | Namespace | Role |
| --- | --- | --- |
| `src/types/{error,features,types}.goose` | `wtype` | Value/heap/composite types, `FeatureSet`, `ResourceLimits`, fixed-size `Error` |
| `src/decode/{reader,module,decoder}.goose` | `wdec` | Bounded LEB128/UTF-8 decoder, flat-arena `Module`, branch-hint inspection |
| `src/validate/{subtype,validator}.goose` | `wval` | Recursive type group subtyping, constant expression checks, polymorphic body validator |
| `src/runtime/{numeric,v128,store,exec}.goose` | `wrt` | Exact IEEE-754 & wide arithmetic, 236+20 software SIMD, lazy 64 KiB paged memory, GC, exceptions, continuations, interpreter |
| `src/aot/{elf,x64_asm,x64_codegen,a64_codegen,c_codegen,rust_codegen}.goose` | `waot` | Direct x86-64 & AArch64 ELF64 (`ET_EXEC` + `ET_DYN` ABI 8) compilers, plus C99 & safe-Rust backends |
| `src/wasi/preview1.goose` | `wwasi` | WASI Preview 1 host functions |
| `src/goose_host/host.goose` | `wgoose` | Goose-to-Wasm host imports (`goose.*`, `env.gs_os_*`, timing JSON) |
| `src/conformance/{sexpr,wat,wast}.goose` | `wconf` | S-expression parser, WAT->Wasm encoder, `.wast` runner with `spectest` host |
| `src/component/{wit,binary}.goose` | `wcomp` | WIT parser, Component Model binary decoder (`0x0d`), Canonical ABI layout helpers |
| `src/bindgen/codegen.goose` | `wbind` | WIT-to-Goose and WIT-to-Rust code generator |
| `src/wtime_*.goose` | (entrypoints) | `wtime-cli`, `wtime-aot`, `wtime-wasi`, `wtime-goose`, `wtime-conformance`, `wtime-run`, `wtime-bindgen`, `wtime-c-api` |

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

Raw sandboxed ELF64 binaries live at `build/<tool>.elf` (invoked with `--allow-files DIR -- ...`). Convenience launchers live at `build/<tool>`.
