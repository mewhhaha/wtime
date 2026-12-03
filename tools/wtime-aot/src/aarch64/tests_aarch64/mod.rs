//! Verification tests for `--backend aarch64`:
//! 1. Disassembles emitted AArch64 ELF64 `ET_DYN` (`.so`) and static `ET_EXEC` binaries with
//!    `llvm-objdump --triple=aarch64 -d` to assert 100% valid ARMv8-A encodings (zero `<unknown>`).
//! 2. Executes emitted AArch64 machine code directly inside a self-contained pure-Rust
//!    (`#![forbid(unsafe_code)]`) AArch64 user-mode functional emulator and differentially verifies
//!    exact return values, linear memory bytes, and traps against `wtime-runtime` across:
//!    - Integer arithmetic, shifts, rotates, clz/ctz/popcnt, div/rem + div0/overflow traps
//!    - Floating-point (`f32`/`f64`, NaN, -0.0, min/max, rounding, all 16 trunc ops)
//!    - Linear memory (Wasm32 & `memory64`, OOB traps, bulk `copy`/`fill`, `size`/`grow`)
//!    - `br_table`, recursion, multi-value calls, `call_indirect` + traps
//!    - Real auto-vectorized kernels (`graph_bfs.wasm`, `parser_hash.wasm`, `image_filter.wasm`,
//!      plus an `f64x2` SLP + `psadbw` kernel)!

// Keep the backend paths used inside the moved tests available through `super`.
#[cfg(unix)]
use super::inc_cache;
use super::{
    FIRST_OUTLINE_HELPER, asm, compile_wasm_to_aarch64_detailed,
    compile_wasm_to_aarch64_so_with_layout, compile_wasm_to_aarch64_so_with_layout_and_outline,
    compile_wasm_to_aarch64_so_with_startup_layout,
    compile_wasm_to_aarch64_so_with_startup_layout_and_outline, lower, outline,
    patch_fragment_branch, regalloc, runtime,
};

mod cdylib_abi;
mod emulator;
mod hardening;
mod helpers;
mod host_views;
mod optimization;
mod scalar;
mod simd;
mod startup_outline;
mod store_gc;
mod wave1;
