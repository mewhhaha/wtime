//! Differential oracle comparing the interpreter and verified native x64 code
//! in unoptimized, Speed, and SpeedAndSize modes on baseline and host SIMD ISAs.

// Keep the backend paths used inside the moved tests available through `super`.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use super::{StoreContextRestore, ir, module, opt, tests_unit, verify};

mod fixtures;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod helpers;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod simd_opcodes;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod control;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod gc;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod interfaces;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod memory;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod scalar;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod simd;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod size_and_opt;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod wave1;

pub(crate) use fixtures::{
    build_bulk_memory_and_table_ops_test_wasm, build_custom_descriptors_test_wasm,
    build_exception_handling_test_wasm, build_multi_memory_test_wasm,
    build_stage9_loop_opt_test_wasm, build_table64_and_funcref_test_wasm,
    build_wide_arithmetic_test_wasm,
};
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(super) use helpers::get_oracle_driver;
