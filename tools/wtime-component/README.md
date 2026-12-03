# `wtime-component`

Standalone `#![forbid(unsafe_code)]`, `#![warn(missing_docs)]`, zero-external-dependency
**WebAssembly Component Model** and **WASI Preview 2 (`0.2.0`)** implementation targeting
`wtime-runtime`.

Like `tools/wtime-wasi` and `tools/wtime-aot`, `wtime-component` lives in its own isolated
Cargo workspace so the core `wtime-*` crates keep their zero-external-dependency budget untouched.

## Implemented Subsystems

1. **Component Model Binary Decoder & Static Validator (`src/binary.rs`, `src/types.rs`)**
   - Decodes standard Component Model binaries (`\0asm`, version `0x0d 0x00`, layer `0x01 0x00`),
     sections `0`–`11`:
     - Custom (`0`), Core Module (`1`), Core Instance (`2`, instantiate & inline exports),
       Core Type (`3`), Nested Component (`4`), Component Instance (`5`), Alias (`6`: instance
       export, core instance export, outer), Component Type (`7`: defined types, func, component,
       instance, resource), Canonical (`8`: `canon lift`, `canon lower`, `canon resource.new`,
       `canon resource.drop`, `canon resource.rep`), Start (`9`), Import (`10`), Export (`11`).
   - Enforces index bounds, embedded core module validation (via `wtime-validate`), canonical
     option constraints (e.g. `post-return` forbidden on `canon lower`), and configurable
     anti-DoS `ComponentLimits` (nesting depth, section counts, string/list caps, handle limits).

2. **Canonical ABI Engine (`src/canon.rs`, `src/value.rs`)**
   - Complete `ComponentVal` representation across all Component Model types.
   - Spec-accurate `byte_size`, `alignment`, `flat_types`, `MAX_FLAT_PARAMS = 16`, and
     `MAX_FLAT_RESULTS = 1`.
   - Bidirectional `lift` and `lower` (flat registers and linear memory), UTF-8 / UTF-16 /
     Latin-1+UTF-16 string encodings, `cabi_realloc` allocation, `post-return` cleanup, spilled
     `>16` parameters and spilled multi-field results, NaN canonicalization, and strict validation
     of UTF-8, UTF-16, Unicode scalar values (`char`), discriminants, alignment, and memory bounds.

3. **Resource Handle Table (`src/resource.rs`)**
   - Nominal `ResourceTypeId` identity, non-zero handle IDs, `own<R>` move semantics, dynamic
     borrow reference counting (`num_lends`), trapping on dropping or transferring a lent handle
     while `num_lends > 0`, automatic RAII borrow release at call exit (`ActiveCallScope`), and
     both host and guest core WebAssembly destructors.

4. **Component Linker & Instantiation (`src/linker.rs`, `src/instance.rs`)**
   - `ComponentLinker` and `ComponentInstance` instantiating components onto `wtime-runtime`,
     wiring core modules/instances, `canon lift`, `canon lower`, `canon resource.{new,drop,rep}`,
     nested component composition, and `Start` sections.

5. **WIT Text Parser (`src/wit.rs`)**
   - Zero-dependency recursive-descent parser for WIT `package`, `interface`, `world`, `use`,
     `record`, `variant`, `enum`, `flags`, `type` aliases, `resource` (`constructor`, methods,
     `static func`), `import`, `export`, and feature gates (`@since(...)`), producing the shared
     `ComponentType` AST.

6. **WASI Preview 2 (`src/wasi_p2.rs`)**
   - Wires core WASI `0.2.0` interfaces onto `ComponentLinker` backed directly by
     `wtime_wasi::WasiCtx`:
     - `wasi:io/error@0.2.0`
     - `wasi:io/poll@0.2.0`
     - `wasi:io/streams@0.2.0`
     - `wasi:clocks/wall-clock@0.2.0`
     - `wasi:clocks/monotonic-clock@0.2.0`
     - `wasi:random/random@0.2.0`
     - `wasi:cli/environment@0.2.0`
     - `wasi:cli/exit@0.2.0`
     - `wasi:cli/stdin@0.2.0`
     - `wasi:cli/stdout@0.2.0`
     - `wasi:cli/stderr@0.2.0`
     - `wasi:filesystem/types@0.2.0`
     - `wasi:filesystem/preopens@0.2.0` (capability-confined via `wtime-wasi` preopens)

## Verification

```bash
cargo fmt --manifest-path tools/wtime-component/Cargo.toml -- --check
cargo clippy --locked --manifest-path tools/wtime-component/Cargo.toml --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --manifest-path tools/wtime-component/Cargo.toml
cargo test --locked --manifest-path tools/wtime-component/Cargo.toml
cargo test --locked --doc --manifest-path tools/wtime-component/Cargo.toml
python3 -B tools/checks/dependency_budget.py
```
