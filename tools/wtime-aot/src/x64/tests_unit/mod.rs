//! Unit tests for the x64 backend.

use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use wtime_types::{FuncType, ValType};

use super::asm::{Asm, Cond, Gp, Mem, Xmm};
use super::elf::{ElfLayout, ExportDef};
use super::ir::{
    Block, BlockId, Inst, IntBinOp, IrFunc, Op, Term, Ty, Val, ValRange, lower_wasm_to_ir,
    lower_wasm_to_ir_unopt,
};
use super::lower::{MoveLoc, TargetIsa, emit_parallel_moves};
use super::module::{
    CompileBudget, MAX_CTX_BYTES, MAX_LIVENESS_BYTES, X64ConstVal, X64Module, admit_x64_module,
    x64_validate_features, x64_validate_limits,
};
use super::regalloc::{Loc, allocate};
use super::{
    CtxLayout, X64CompileError, X64CompileOptions, compile_wasm_to_x64_so,
    parse_x64_target_cpu_syntax, resolve_x64_isa, verify_alloc, verify_ir,
};

mod admission;
mod asm_abi;
mod bounds_checks;
mod cache_pgo;
pub(crate) mod gc_store;
mod helpers;
mod optimization;
mod regalloc;
mod scalar;
mod simd;
mod spectre;
mod wave1;

pub use helpers::*;
