//! SSA IR (`x64::ir::IrFunc`) -> AArch64 machine-code lowering (`#![forbid(unsafe_code)]`).
//!
//! Register conventions:
//! - Pinned: `X28 = Ctx*`, `X27 = mem_base`, `X26 = mem_len`, `X25 = pinned_global` (optional).
//! - Scratch (never allocated):
//!   - `X16`: primary scratch & trap status return (`W16`: `0` = ok, `1..=22` = trap)
//!   - `X17`: secondary scratch & parallel-move cycle break
//!   - `X24`: tertiary scratch (mem-to-mem move temp & wide address/offset materialization)
//!   - `V30`, `V31`: FP/V128 scratch registers

use super::asm::{A64Asm, Label, Reg, VReg};
use super::regalloc::A64AllocResult;
use crate::x64::CtxLayout;
use crate::x64::ir::{IrFunc, Val, ValRange};
use crate::x64::module::X64Module;
use driver::FunctionAssembly;
use gc::{CardMarkStub, ColdGcAllocStub, GcAllocBatchAction, SharedGcKey};
use std::collections::HashMap;
use std::ops::Range;

mod arith;
mod atomics;
mod control;
mod driver;
mod gc;
mod mem;
mod moves;
mod simd;

pub use driver::lower_ir_to_aarch64;
pub(super) use driver::{lower_ir_to_aarch64_with_budget, lower_ir_to_aarch64_with_startup};
pub use moves::{emit_load_off, emit_store_off};

pub const CTX_REG: Reg = Reg::X28;
pub const MEM_BASE_REG: Reg = Reg::X27;
pub const MEM_LEN_REG: Reg = Reg::X26;
pub const PINNED_GLOB_REG: Reg = Reg::X25;

pub const SGP1: Reg = Reg::X16;
pub const SGP2: Reg = Reg::X17;
pub const SGP3: Reg = Reg::X24;
pub const SFP1: VReg = VReg::V30;
pub const SFP2: VReg = VReg::V31;

/// Intra-block live integer NZCV flag state preserved across flag-clean AArch64 instructions
/// (`mov`, `csel`, `fcsel`, `ldr`, `str`, `add`, `sub`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum A64LiveFlags {
    IntRR { is64: bool, a: Val, b: Val },
    IntRI { is64: bool, a: Val, imm: i32 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fragment {
    Entry,
    Cold,
}

#[derive(Clone, Copy)]
pub(super) struct FragmentOffset {
    pub fragment: Fragment,
    pub offset: usize,
}

/// Exact sub-range FDE descriptor (`[start_off .. end_off)` relative to its fragment start).
pub(super) struct FragmentEhRange {
    pub start_off: u32,
    pub end_off: u32,
    pub info: Option<crate::x64::dwarf::FnDebugInfo>,
}

#[derive(Default)]
pub(super) struct StartupCode {
    pub blocks: Vec<(Fragment, Range<usize>)>,
    pub cold: Option<ColdCode>,
}

pub(super) struct ColdCode {
    pub asm: A64Asm,
    pub branches: Vec<(FragmentOffset, FragmentOffset)>,
    pub jump_tables: Vec<(FragmentOffset, Vec<FragmentOffset>)>,
    pub entry_eh_ranges: Vec<FragmentEhRange>,
    pub eh_ranges: Vec<FragmentEhRange>,
}

pub(super) struct ColdFuelStub {
    pub(super) slow_lbl: Label,
    pub(super) retry_lbl: Label,
    pub(super) bb: u32,
    pub(super) cost: u32,
}

struct LowerA64<'a> {
    ir: &'a IrFunc,
    alloc: &'a A64AllocResult,
    layout: &'a CtxLayout,
    module: &'a X64Module,
    asm: FunctionAssembly,
    bb_labels: Vec<Label>,
    trap_block_codes: &'a [Option<u8>],
    trap_stubs: Vec<(u8, Label)>,
    stack_check_trap: Option<Label>,
    trap_prop: Option<Label>,
    trap_interrupt: Option<Label>,
    trap_out_of_fuel: Option<Label>,
    epilogue_ok: Option<Label>,
    epilogue_trap: Option<Label>,
    restore_ctx_stub: Option<Label>,
    edge_tramps: Vec<(Label, u32, ValRange, Option<u32>)>,
    edge_tramp_cache: HashMap<(u32, u32, u32, Option<u32>), Label>,
    gc_alloc_stubs: Vec<ColdGcAllocStub>,
    fuel_yield_stubs: Vec<ColdFuelStub>,
    bump_helpers: HashMap<SharedGcKey, Label>,
    bump_helper_order: Vec<(SharedGcKey, Label)>,
    card_mark_stubs: Vec<CardMarkStub>,
    known_young: Vec<bool>,
    young_trail: Vec<u32>,
    cur_bb: u32,
    cur_inst: u32,
    is_cold: bool,
    outline_blocks: Vec<bool>,
    cur_gc_alloc_action: GcAllocBatchAction,
    used_callee_gp: Vec<Reg>,
    saved_gp_base: i32,
    saved_fp_lr_off: i32,
    frame_size: i32,
    pushed_callee_mask: u8,
    hoisted_int_reg: Option<Reg>,
    elided_gc_null_checks: Vec<Vec<u32>>,
    /// SSA values statically known to hold an immediate `i31` (tagged non-heap ref), enabling
    /// card-marking write-barrier elision matching the x86-64 backend.
    val_is_i31: Vec<bool>,
    /// Lazily populated map of SSA `Val`s whose AArch64 defining write guarantees bits `32..63 == 0`,
    /// allowing redundant `uxtw` on `I32WrapI64`/`I64ExtendI32U` to be elided.
    val_upper32_zero: Option<Vec<bool>>,
    /// Lazily populated map of SSA `Val`s defined by `Op::ConstI32(c)` for direct immediate
    /// NEON shift lowering (`SHL`/`SSHR`/`USHR` imm).
    val_const_i32: Option<Vec<Option<i32>>>,
    /// Intra-block live integer NZCV flags for redundant `cmp` elision across adjacent
    /// `Op::CmpSelect` / `Term::CmpBranch` instructions.
    live_flags: Option<A64LiveFlags>,
}
