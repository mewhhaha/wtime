//! Self-contained pure-Rust (`#![forbid(unsafe_code)]`) Wasm -> Linux x86-64 LP64
//! ELF64 `.so` compiler (`wtime-aot --backend x64`).

pub mod asm;
pub mod dwarf;
pub mod elf;
pub mod gc_rt;
pub mod inc_cache;
pub mod ir;
pub mod lower;
pub mod module;
mod object;
mod outline;
mod startup;
pub use outline::{NativeOutlineFunction, NativeOutlinePlan, NativeOutlineSite};
pub use startup::{
    NativeStartupFunction, NativeStartupFunctionRange, NativeStartupLayout, NativeStartupPlan,
};
pub mod opt;
pub mod regalloc;
pub mod runtime;
pub mod simd_lower;
pub(crate) mod sort;
pub mod standalone_rt;
pub mod store_rt;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests_abi_faults;
#[cfg(test)]
pub(crate) mod tests_oracle;
#[cfg(test)]
pub(crate) mod tests_unit;
pub mod verify;

mod compile;
mod layout;

pub use compile::*;
pub use layout::*;

#[cfg(test)]
pub use verify::verify_alloc;
pub use verify::{verify_alloc_with_config, verify_ir};

#[cfg(test)]
use compile::build_shared_rodata;
#[cfg(test)]
use lower::TargetIsa;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
use module::X64Target;
#[cfg(test)]
use module::{CompileBudget, x64_validate_features, x64_validate_limits};
use runtime::TRAP_MESSAGES;
