# wtime-bindgen

Zero-dependency, `#![forbid(unsafe_code)]` WIT-to-Rust host bindings generator for
`wtime-component-host`.

## Features

- Emits strongly-typed Rust types for WIT records, variants, enums, flags, resources,
  and WASI 0.3 async handles (`FutureHandle<T>`, `StreamHandle<T>`, `ErrorContextHandle`).
- Generates synchronous `Host` and asynchronous `AsyncHost` traits plus `add_to_linker`
  and `add_to_linker_async` registration helpers.
- Emits pre-bound world export structs using zero-allocation
  `wtime_component_host::TypedComponentFunc<P, R>` handles for eligible signatures.
- Deterministic, rustfmt-clean output with zero external dependencies beyond local
  workspace crates.

## Usage

```bash
wtime-bindgen path/to/world.wit -o src/bindings.rs
wtime-bindgen path/to/world.wit --world my-world --async-exports --async-imports -o src/bindings.rs
```

Run `wtime-bindgen --help` for all options.
