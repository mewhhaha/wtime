//! Compact block-parameter SSA IR, single-pass Wasm -> SSA lowering, and fast O(N) optimizations.

#![allow(dead_code)]

mod function;
mod lowering;
mod op;
mod optimize;
mod types;

pub use function::{
    Block, BrTableData, ByteMaskCombine, CTX_FLAG_CLOBBERS_MEM_REGS, CTX_FLAG_TAIL_SWITCH,
    CmpBranchKind, Inst, IrFunc, MAX_OUTER_SIMD_VREGS, OuterSimdLoopDesc, OuterSimdStep, Term,
    WideChainDesc, WideStep, WideStepOp,
};
pub(in crate::x64) use lowering::lower_body;
pub use lowering::{
    lower_wasm_to_ir, lower_wasm_to_ir_unopt, lower_wasm_to_ir_with_budget,
    lower_wasm_to_ir_with_budget_and_scratch,
};
pub use op::{AtomicRmwOp, AtomicWidth, ContResumeKind, Op};
pub use optimize::{
    OptIrScratch, optimize_ir, optimize_ir_with_budget, optimize_ir_with_budget_and_scratch,
};
pub use types::{
    BlockId, CmpOp, FloatBinOp, FloatUnOp, GcFieldLoadKind, GcHeapTarget, IntBinOp, LoadKind, Res,
    SimdLaneKind, SimdSplatKind, StoreKind, TruncOp, Ty, V128_UN_I32X4_EXTEND_LOW_I8X16_U, Val,
    ValRange, ValRefKind, VecElemKind, VecReduceKind,
};
