# Agent instructions

## Architecture and invariants

- All of `wtime` is written in pure Goose (`src/`) with zero Rust or C runtime dependencies.
- Compilation uses `goosew` (`--target wasm-direct --wasm-memory64`) paired with the
  previous `wtime-aot` bootstrap compiler (`--backend x64` / `--backend aarch64`) via
  `python3 -B scripts/build.py`.
- Keep core library layering acyclic:
  `types` -> `decode` -> `validate` -> `runtime` -> tools (`aot`, `wasi`, `goose_host`,
  `conformance`, `component`, `bindgen`, `c_api`).
- Keep `--backend x64`, `--backend aarch64`, `--backend c`, and `--backend rust` in
  `src/aot/` aligned on the `wtime-aot` cdylib ABI 8 contract documented in
  `docs/wtime-aot/x64-abi.md`.

## Verification

- Type-check all 8 entrypoints with `python3 -B scripts/build.py --check-only`.
- Build all binaries via `goosew` + previous `wtime-aot` and run the full end-to-end
  test suite with `python3 -B scripts/test.py` (pass `--goosew` / `--wtime-aot` if
  not on `PATH`).
- Run Python scripts with `python3 -B` to avoid writing `__pycache__` bytecode into
  the tree.
