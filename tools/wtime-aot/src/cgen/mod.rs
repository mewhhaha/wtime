//! Fast C99 + parallel `clang` + `ld.lld` backend for `wtime-aot --blot-cdylib`.
//!
//! Shares all Wasm validation and static analyses (`Module`) with `codegen`,
//! translates each function to flat, zero-UB C99 (labels + `goto`, `memcpy`
//! unaligned loads/stores, SysV register-pair return structs, `__builtin_expect`
//! cold traps, reused per-slot scratch variables, shared trap labels, static
//! `call_indirect` jump tables), shards functions across all CPU cores with
//! adaptive opt-levels and per-shard content-addressed `.o` caching, and links
//! with `ld.lld` into a Blot ABI 8 `library.so`.

mod abi;
mod arith;
mod build;
mod control;
mod function;
mod host_range;
mod mem;
mod outline;
mod runtime;
mod simd;
mod sources;
#[cfg(test)]
mod tests;
mod toolchain;

pub use build::{build_c_blot_cdylib, build_c_blot_cdylib_with_info};
pub use sources::{generate_c, generate_c_with_deadline};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) use toolchain::elf64_has_x86_shstk_property;
pub(crate) use toolchain::find_in_path;
pub use toolchain::{
    CcInfo, cc_target_fingerprint_with_deadline, detect_cc_with_deadline, verify_cc_unchanged,
};

use crate::codegen::Module;
use abi::MultiRets;
use arith::c_numeric_arity;
use control::{block_type, emit_c_insn};
use function::CEmitter;
use mem::memory_operands;
use std::collections::{BTreeMap, BTreeSet};
use wtime_types::ValType;
use wtime_validate::{Immediate, Instruction};

type Res<T> = Result<T, String>;

/// Optimization policy for the C99 backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum COpt {
    /// Adaptive: `-O2` for normal functions (`< 3000` insns) and `-O1` for
    /// giant functions (`>= 3000` insns) so LLVM compiles huge functions fast
    /// while still optimizing hot tight loops at full `-O2`.
    Auto,
    O2,
    O1,
    O0,
}

impl COpt {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(COpt::Auto),
            "O2" | "2" => Ok(COpt::O2),
            "O1" | "1" => Ok(COpt::O1),
            "O0" | "0" => Ok(COpt::O0),
            _ => Err(format!(
                "invalid --c-opt {s:?} (expected auto, O2, O1, or O0)"
            )),
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            COpt::Auto => "auto",
            COpt::O2 => "O2",
            COpt::O1 => "O1",
            COpt::O0 => "O0",
        }
    }
}
