# wtime-bindgen-macro

Zero-dependency, `#![forbid(unsafe_code)]` procedural macro crate providing
`bindgen!()` for `wtime-component-host`.

Built exclusively on Rust's built-in `proc_macro` crate and `wtime-bindgen` (no
`syn`, `quote`, or `proc-macro2`), `bindgen!()` parses inline WIT definitions or
`.wit` files on disk at compile time and expands directly into strongly-typed
Rust host traits (`Host` / `AsyncHost`) and pre-bound `TypedComponentFunc`
world wrappers.

## Usage

### Inline WIT string

```rust
wtime_bindgen_macro::bindgen!(r#"
    package demo:math@0.1.0;
    interface calc {
        add: func(a: u32, b: u32) -> u32;
    }
    world app {
        import calc;
        export run: func(x: u32, y: u32) -> u32;
    }
"#);
```

### Structured options table (inline or `.wit` file path)

```rust
wtime_bindgen_macro::bindgen!({
    path: "wit/world.wit",
    world: "app",
    async_exports: true,
    async_imports: true,
    derive_serde: false,
    module_prefix: "wtime_component_host",
});
```

When `path` is specified, paths are resolved relative to `CARGO_MANIFEST_DIR`
and the macro emits `const _: &[u8] = include_bytes!(...);` so Cargo
automatically rebuilds whenever the referenced `.wit` file changes.

## Supported Options

| Option | Type | Default | Description |
| --- | --- | --- | --- |
| `inline` | string literal | — | Inline WIT source text (mutually exclusive with `path`). |
| `path` | string literal | — | Path to a `.wit` file relative to `CARGO_MANIFEST_DIR` (or absolute). |
| `world` | string literal | all worlds | Specific WIT world name to generate bindings for. |
| `async_exports` | `bool` | `false` | Emit `*_async` wrapper methods for all exported functions. |
| `async_imports` | `bool` | `false` | Emit `AsyncHost` traits and `add_to_linker_async` for all imports. |
| `derive_serde` | `bool` | `false` | Derive `serde::Serialize` and `serde::Deserialize` on eligible data types. |
| `module_prefix` | string literal | `"wtime_component_host"` | Rust crate path prefix for runtime types. |
