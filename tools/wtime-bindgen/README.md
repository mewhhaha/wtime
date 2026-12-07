# wtime-bindgen

Zero-dependency, `#![forbid(unsafe_code)]` WIT-to-Rust host and guest bindings
generator for `wtime-component-host` (plus the companion `wtime-bindgen-macro`
`bindgen!` proc-macro crate).

## Features

- Accepts single `.wit` files or multi-file `wit/` directories with `wit/deps/`
  package resolution.
- Emits strongly-typed Rust types for WIT records, variants, enums, flags,
  resources, and WASI 0.3 async handles (`FutureHandle<T>`, `StreamHandle<T>`,
  `ErrorContextHandle`), with optional `--derive-serde`.
- Generates host-side synchronous `Host` and asynchronous `AsyncHost` traits,
  `add_to_linker` / `add_to_linker_async` helpers, and pre-bound world export
  structs using zero-allocation `wtime_component_host::TypedComponentFunc<P, R>`
  handles for eligible signatures.
- Generates guest-side `wasm32` Rust bindings with `--guest`.
- Deterministic, rustfmt-clean output with zero external dependencies beyond
  local workspace crates.

## Usage

```bash
wtime-bindgen path/to/world.wit -o src/bindings.rs
wtime-bindgen path/to/wit/ --world my-world --async-exports --async-imports -o src/bindings.rs
wtime-bindgen path/to/wit/ --guest --world my-world -o src/guest_bindings.rs
```

Run `wtime-bindgen --help` for all options (`--derive-serde`,
`--module-prefix`, `--version`, etc.).
